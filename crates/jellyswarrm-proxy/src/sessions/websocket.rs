use super::{
    models::InboundMessage, snapshots, transport::OUTBOUND_CAPACITY, valid_session, SessionContext,
};
use crate::AppState;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::StatusCode,
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    sync::mpsc,
    time::{Duration, Instant, MissedTickBehavior},
};
use tracing::{debug, info};

pub async fn websocket(
    State(state): State<AppState>,
    session: SessionContext,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    Ok(ws
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| handle(state, session, socket)))
}

/// Jellyfin's periodic subscription data is "initialDelayMs,intervalMs".
fn subscription_interval(data: &serde_json::Value) -> Option<(Duration, Duration)> {
    let value = data.as_str()?;
    let mut parts = value.split(',');
    let initial: u64 = parts.next()?.trim().parse().ok()?;
    let interval: u64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((
        Duration::from_millis(initial.min(30_000)),
        Duration::from_millis(interval.clamp(250, 30_000)),
    ))
}

async fn handle(state: AppState, session: SessionContext, socket: WebSocket) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::channel(OUTBOUND_CAPACITY);
    let generation = state
        .syncplay
        .register_websocket(session.session_id.clone(), tx)
        .await;
    let transport = &state.client_sessions.transport;
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut subscription: Option<(Instant, Duration)> = None;
    let mut auth_check = Instant::now();
    let mut last_inbound = Instant::now();
    let opened_at = Instant::now();
    let mut inbound_frames: u64 = 0;
    let mut ever_subscribed = false;
    // Every way out of this loop names itself, because a socket closing is not
    // a local event: the client reconnects, the server resends the group and
    // its play queue, and so anything that makes sockets churn is paid for by
    // the whole SyncPlay group. There are ten exits here and, once the loop has
    // ended, nothing to tell them apart - so each one says which it was, and
    // the line below reports it with the shape of the connection that took it.
    let reason = loop {
        tokio::select! {
            outbound = rx.recv() => {
                let Some(text) = outbound else { break "outbound queue closed"; };
                if !transport.is_current(&session.session_id, generation) { break "no longer registered (outbound)"; }
                if !tokio::time::timeout(Duration::from_secs(10), sender.send(Message::Text(text.into()))).await.is_ok_and(|r| r.is_ok()) { break "outbound write failed or timed out"; }
            }
            inbound = receiver.next() => {
                let Some(Ok(inbound)) = inbound else { break "inbound stream ended or errored"; };
                if !transport.is_current(&session.session_id, generation) { break "no longer registered (inbound)"; }
                inbound_frames += 1;
                last_inbound = Instant::now();
                transport.mark_active(&session.session_id, generation);
                state.client_sessions.touch(&session.session_id).await;
                match inbound {
                    Message::Text(text) => if let Ok(message) = serde_json::from_str::<InboundMessage>(&text) {
                        match message.message_type.to_ascii_lowercase().as_str() {
                            "keepalive" => { let _ = transport.send_on(&session.session_id, generation, "KeepAlive", &serde_json::Value::Null); }
                            "sessionsstart" => if let Some((delay, period)) = subscription_interval(&message.data) {
                                ever_subscribed = true;
                                subscription = Some((Instant::now() + delay, period));
                            },
                            "sessionsstop" => subscription = None,
                            _ => {}
                        }
                    },
                    Message::Ping(payload) => {
                        if !tokio::time::timeout(Duration::from_secs(10), sender.send(Message::Pong(payload))).await.is_ok_and(|r| r.is_ok()) { break "pong write failed or timed out"; }
                    }
                    Message::Close(_) => break "client sent a close frame",
                    _ => {}
                }
            }
            _ = interval.tick() => {
                // Split for the log's sake: being dropped from the hub and going
                // quiet are the same shutdown but very different diagnoses.
                if !transport.is_current(&session.session_id, generation) { break "no longer registered (tick)"; }
                if last_inbound.elapsed() > Duration::from_secs(60) { break "no inbound frame for 60s"; }
                if auth_check.elapsed() >= Duration::from_secs(15) {
                    let Some(current) = state.client_sessions.get(&session.session_id).await else { break "session gone from the store"; };
                    if !matches!(valid_session(&state, &current).await, Ok(true)) { break "session no longer authorised"; }
                    auth_check = Instant::now();
                }
                if let Some((next, period)) = subscription {
                    if Instant::now() >= next {
                        // A periodic status snapshot is never worth the
                        // connection. Its outbound queue is shared with
                        // SyncPlay's commands and holds OUTBOUND_CAPACITY, so a
                        // burst of those fills it - and closing the socket here
                        // costs the client its connection, which it rebuilds by
                        // reconnecting, which makes the server resend the group
                        // and its queue, which restarts the client's playback,
                        // which produces another burst. That loop ran about
                        // once a second and paused every other member of the
                        // group along with it. Skip the tick instead.
                        match snapshots(&state, &session.user.id).await {
                            Ok(sessions) => {
                                if let Err(status) =
                                    transport.send_on(&session.session_id, generation, "Sessions", &sessions)
                                {
                                    debug!(session_id = %session.session_id, %status, "Skipped a session snapshot push");
                                }
                            }
                            Err(status) => {
                                debug!(session_id = %session.session_id, %status, "Could not build a session snapshot");
                            }
                        }
                        subscription = Some((Instant::now() + period, period));
                    }
                }
            }
        }
    };
    info!(
        session_id = %session.session_id,
        %generation,
        reason,
        lifetime_ms = opened_at.elapsed().as_millis(),
        inbound_frames,
        ever_subscribed,
        "Client websocket closed"
    );
    state
        .syncplay
        .unregister_websocket_with_grace(session.session_id, generation)
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subscriptions_are_bounded_and_invalid_requests_are_ignored() {
        assert_eq!(
            subscription_interval(&serde_json::json!("100,800")),
            Some((Duration::from_millis(100), Duration::from_millis(800)))
        );
        assert_eq!(
            subscription_interval(&serde_json::json!("0,0")).unwrap().1,
            Duration::from_millis(250)
        );
        assert!(subscription_interval(&serde_json::json!("100,-1")).is_none());
    }
}
