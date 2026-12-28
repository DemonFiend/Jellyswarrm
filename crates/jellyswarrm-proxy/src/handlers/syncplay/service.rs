use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, RwLock};
use tokio::time::{sleep, Duration};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::sessions::transport::ConnectionHub;
pub(crate) use crate::sessions::SessionContext;
#[cfg(test)]
use crate::user_authorization_service::User;

use super::models::{
    GroupInfoDto, GroupParticipant, GroupStateType, GroupStateUpdate, GroupUpdateEnvelope,
    GroupUpdateType, PlayQueueUpdate, PlayQueueUpdateReason, SendCommandEnvelope, SendCommandType,
    SyncPlayGroup,
};

pub(crate) const DEFAULT_PING_MS: i64 = 500;

/// How far behind the group a member may start before it is worth correcting.
const MAX_START_LAG_TICKS: i64 = 20_000_000;
/// Attempts per start: a second one covers a slow seek, more would only annoy.
const MAX_REALIGNMENTS: u8 = 2;
const WEBSOCKET_DISCONNECT_GRACE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct SyncPlayState {
    groups: HashMap<Uuid, SyncPlayGroup>,
    session_to_group: HashMap<String, Uuid>,
    transport: ConnectionHub,
    disconnect_grace_ids: HashMap<String, Uuid>,
}

impl SyncPlayState {
    /// Send a raw websocket message to a single session.
    ///
    /// Delivery is best effort: `ConnectionHub` drops a message when the
    /// member's outbound queue is full, and reports a connection that has
    /// already gone. SyncPlay's state machine assumes a command arrived, so a
    /// silent drop leaves the group believing a member is in step when it
    /// never heard the command - and the member sits paused while everyone
    /// else plays. Nothing can re-deliver it from here, so at least say so.
    fn send_to_session<T: Serialize>(
        &mut self,
        session_id: &str,
        msg_type: &'static str,
        data: &T,
    ) {
        if let Err(status) = self.transport.send(session_id, msg_type, data) {
            warn!(
                session_id = %session_id,
                message_type = msg_type,
                %status,
                "Dropped a SyncPlay message; this member is no longer in step with the group"
            );
        }
    }

    /// Send a group-update envelope to specific sessions.
    pub(super) fn send_group_update(
        &mut self,
        sessions: impl IntoIterator<Item = String>,
        group_id: Uuid,
        update_type: GroupUpdateType,
        data: Value,
    ) {
        let msg = GroupUpdateEnvelope {
            group_id,
            update_type,
            data,
        };
        for session_id in sessions {
            self.send_to_session(&session_id, "SyncPlayGroupUpdate", &msg);
        }
    }

    /// Broadcast a group-update to all participants in a group.
    fn broadcast_group_update(
        &mut self,
        group: &SyncPlayGroup,
        update_type: GroupUpdateType,
        data: Value,
    ) {
        let sessions: Vec<_> = group.participants.keys().cloned().collect();
        self.send_group_update(sessions, group.group_id, update_type, data);
    }

    /// Send a one-shot notification (empty data) to a single session.
    pub(super) fn notify_session(&mut self, session_id: &str, update_type: GroupUpdateType) {
        self.send_group_update(
            std::iter::once(session_id.to_string()),
            Uuid::nil(),
            update_type,
            Value::String(String::new()),
        );
    }

    /// Send a one-shot notification scoped to a known group.
    pub(super) fn notify_session_for_group(
        &mut self,
        session_id: &str,
        group_id: Uuid,
        update_type: GroupUpdateType,
    ) {
        self.send_group_update(
            std::iter::once(session_id.to_string()),
            group_id,
            update_type,
            Value::String(String::new()),
        );
    }

    /// Broadcast a playback command to all group participants.
    pub(super) fn broadcast_command(
        &mut self,
        group: &SyncPlayGroup,
        command: SendCommandType,
        position_ticks: Option<i64>,
        delay_ms: i64,
    ) {
        let when = Utc::now() + chrono::Duration::milliseconds(delay_ms.max(0));
        self.send_command(
            group,
            group.participants.keys(),
            command,
            position_ticks,
            when,
        );
    }

    fn send_command<'a>(
        &mut self,
        group: &SyncPlayGroup,
        session_ids: impl IntoIterator<Item = &'a String>,
        command: SendCommandType,
        position_ticks: Option<i64>,
        when: DateTime<Utc>,
    ) {
        let cmd = SendCommandEnvelope {
            group_id: group.group_id,
            playlist_item_id: group.current_playlist_item_id(),
            when,
            position_ticks,
            command,
            emitted_at: Utc::now(),
        };
        for session_id in session_ids {
            self.send_to_session(session_id, "SyncPlayCommand", &cmd);
        }
    }

    /// A member reported playing while the group is: bring the two together if
    /// it started late.
    ///
    /// The group starts once everyone has reported ready, but Jellyfin Media
    /// Player reports ready before it has loaded anything, so it really starts
    /// several seconds later. Clients do not correct that by themselves unless
    /// their user turned sync correction on. Its early report cannot simply be
    /// ignored: it only loads and reports again once told to play.
    pub(super) fn member_started(
        &mut self,
        group: &mut SyncPlayGroup,
        session_id: &String,
        reported_ticks: i64,
        when: DateTime<Utc>,
    ) {
        let now = Utc::now();
        let when = when.min(now);
        let expected = group.estimated_position_ticks(when);
        let position = SyncPlayGroup::reported_position_ticks(reported_ticks, expected);
        if position + MAX_START_LAG_TICKS < group.start_position_ticks {
            // Not even where the group started, so it has not loaded yet.
            return;
        }
        let others_started = group
            .participants
            .iter()
            .any(|(id, member)| id != session_id && member.has_started);
        let start_delay_ms = group.ping_delay_ms();
        let Some(member) = group.participants.get_mut(session_id) else {
            return;
        };
        member.has_started = true;
        let lag_ticks = expected - position;
        if lag_ticks <= MAX_START_LAG_TICKS {
            return;
        }
        let lag_ms = lag_ticks / 10_000;

        if !others_started {
            // Nobody is watching yet, so the group can start here and now
            // without anyone missing or repeating anything. A client that is
            // already playing obeys an Unpause by carrying on.
            group.set_position(position, when);
            let resume_at = now + chrono::Duration::milliseconds(start_delay_ms);
            info!(
                group_id = %group.group_id,
                session_id = %session_id,
                lag_ms,
                "SyncPlay group clock moved back to its first member to start"
            );
            self.send_command(
                group,
                group.participants.keys(),
                SendCommandType::Unpause,
                Some(group.estimated_position_ticks(resume_at)),
                resume_at,
            );
            return;
        }

        if member.realignments >= MAX_REALIGNMENTS {
            return;
        }
        // Allow for the pause and seek; if that was not enough, the new
        // position took loading too, about as long as the lag that remains.
        let lead_ms = if member.realignments == 0 {
            start_delay_ms.max(1500)
        } else {
            (lag_ms + 1500).min(10_000)
        };
        member.realignments += 1;
        let resume_at = now + chrono::Duration::milliseconds(lead_ms);
        let target = Some(group.estimated_position_ticks(resume_at));
        info!(
            group_id = %group.group_id,
            session_id = %session_id,
            lag_ms,
            "Moving a SyncPlay member that started late to the group's position"
        );
        // Pausing seeks to the given position. It is dated back because a client
        // forgets a command it has yet to carry out when the next one arrives.
        self.send_command(
            group,
            [session_id],
            SendCommandType::Pause,
            target,
            now - chrono::Duration::seconds(5),
        );
        self.send_command(
            group,
            [session_id],
            SendCommandType::Unpause,
            target,
            resume_at,
        );
    }

    /// Broadcast a state update to all group participants.
    pub(super) fn broadcast_state_update(&mut self, group: &SyncPlayGroup, reason: &'static str) {
        let update = GroupStateUpdate {
            state: group.state.clone(),
            reason,
        };
        self.broadcast_group_update(
            group,
            GroupUpdateType::StateUpdate,
            serde_json::to_value(update).unwrap_or(Value::Null),
        );
    }

    /// Broadcast a play-queue update to all group participants.
    pub(super) fn broadcast_queue_update(
        &mut self,
        group: &SyncPlayGroup,
        reason: PlayQueueUpdateReason,
    ) {
        let sessions: Vec<_> = group.participants.keys().cloned().collect();
        self.send_queue(
            group,
            reason,
            sessions,
            group.queue_updated_at,
            group.start_position_ticks,
        );
    }

    /// Resend the current play queue to specific sessions.
    ///
    /// It keeps the time the queue last changed, so a client that already has
    /// it recognises it and carries on playing. A client that does not have it
    /// starts at `StartPositionTicks` plus the time since `LastUpdate`, so the
    /// position is dated back to match; it can be negative for that reason.
    pub(super) fn send_queue_update_to(
        &mut self,
        group: &SyncPlayGroup,
        reason: PlayQueueUpdateReason,
        sessions: Vec<String>,
    ) {
        let now = Utc::now();
        let age_ms = (now - group.queue_updated_at).num_milliseconds().max(0);
        let position_ticks = if group.playing_item_index.is_some() {
            group.estimated_position_ticks(now) - age_ms.saturating_mul(10_000)
        } else {
            group.start_position_ticks
        };
        self.send_queue(
            group,
            reason,
            sessions,
            group.queue_updated_at,
            position_ticks,
        );
    }

    fn send_queue(
        &mut self,
        group: &SyncPlayGroup,
        reason: PlayQueueUpdateReason,
        sessions: Vec<String>,
        last_update: DateTime<Utc>,
        start_position_ticks: i64,
    ) {
        let playing_item_index = group
            .playing_item_index
            .filter(|index| *index < group.playlist.len())
            .map(|index| index as i64)
            .unwrap_or(-1);

        let update = PlayQueueUpdate {
            reason,
            last_update,
            playlist: group.playlist.clone(),
            playing_item_index,
            start_position_ticks,
            is_playing: group.is_playing,
            shuffle_mode: group.shuffle_mode,
            repeat_mode: group.repeat_mode,
        };
        self.send_group_update(
            sessions,
            group.group_id,
            GroupUpdateType::PlayQueue,
            serde_json::to_value(update).unwrap_or(Value::Null),
        );
    }

    /// Whether every member the group is still waiting on has reported ready.
    ///
    /// `GroupParticipant::is_connected` is a cached flag, and the only thing
    /// that clears it is `unregister_websocket_with_grace` - which returns
    /// early when the closing connection's generation no longer matches the
    /// one the hub holds. So the flag can say "connected" for a member whose
    /// socket is gone, and because such a member is also left mid-buffer, it
    /// blocks the group forever: `Waiting` never resolves, every other member
    /// buffers indefinitely, and the group never empties out of
    /// `/SyncPlay/List`. The hub is the truth about liveness, so ask it too.
    fn all_ready(&self, group: &SyncPlayGroup) -> bool {
        group.participants.iter().all(|(session_id, member)| {
            !member.is_connected
                || !self.transport.is_connected(session_id)
                || !member.is_buffering
                || member.ignore_wait
        })
    }

    /// Resolve the Waiting state: if all participants are ready, transition to
    /// Playing (with delayed unpause) or Paused.
    pub(super) fn resolve_waiting(&mut self, group: &mut SyncPlayGroup, reason: &'static str) {
        if group.state != GroupStateType::Waiting || !self.all_ready(group) {
            return;
        }
        let now = Utc::now();
        let (cmd, delay_ms) = if group.waiting_resume_playing {
            group.state = GroupStateType::Playing;
            group.is_playing = true;
            group.expect_members_to_start();
            (SendCommandType::Unpause, group.ping_delay_ms())
        } else {
            group.state = GroupStateType::Paused;
            group.is_playing = false;
            (SendCommandType::Pause, 0)
        };
        if let Some(position_ticks) = group.pending_position_ticks.take() {
            group.set_position(position_ticks, now);
        }
        if group.is_playing {
            group.position_base_when = now + chrono::Duration::milliseconds(delay_ms.max(0));
        } else {
            group.position_base_when = now;
        }
        group.touch();
        self.broadcast_command(group, cmd, Some(group.start_position_ticks), delay_ms);
        self.broadcast_state_update(group, reason);
    }

    /// Drop members whose connection was lost without the socket task ever
    /// running its cleanup.
    ///
    /// `unregister_websocket_with_grace` is the last statement of that task,
    /// so a task that is cancelled rather than finished - a reverse proxy
    /// dropping an idle upgrade, a client killed outright - never reaches it.
    /// The cached `is_connected` flag then stays `true`, no grace timer is ever
    /// scheduled, and nothing else will ever remove that member: the group
    /// waits on it forever and lingers in `/SyncPlay/List` with a participant
    /// who is not there.
    ///
    /// A graceful disconnect is a different state, because cleanup clears the
    /// flag before the grace timer starts. Those members still have a
    /// reconnect window owed to them, so they are deliberately left alone.
    fn reap_lost_participants(&mut self) {
        let lost: Vec<String> = self
            .groups
            .values()
            .flat_map(|group| group.participants.iter())
            .filter(|(session_id, member)| {
                member.is_connected && !self.transport.is_connected(session_id)
            })
            .map(|(session_id, _)| session_id.clone())
            .collect();

        for session_id in lost {
            warn!(
                session_id = %session_id,
                "Removing a SyncPlay member whose connection was lost without cleanup"
            );
            SyncPlayService::leave_locked(self, &session_id);
        }
    }
}

#[derive(Clone, Default)]
pub struct SyncPlayService {
    state: Arc<RwLock<SyncPlayState>>,
}

impl SyncPlayService {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_transport(ConnectionHub::default())
    }

    pub fn with_transport(transport: ConnectionHub) -> Self {
        Self {
            state: Arc::new(RwLock::new(SyncPlayState {
                transport,
                ..Default::default()
            })),
        }
    }

    pub(crate) async fn end_session(&self, session_id: &str) {
        let mut state = self.state.write().await;
        state.transport.remove(session_id);
        state.disconnect_grace_ids.remove(session_id);
        Self::leave_locked(&mut state, session_id);
    }

    /// Serialize the membership check and enqueue against group joins/mutations.
    pub(crate) async fn send_remote_command(
        &self,
        session_id: &str,
        message_type: &str,
        data: &Value,
        playback_mutation: bool,
    ) -> Result<(), axum::http::StatusCode> {
        let state = self.state.read().await;
        if playback_mutation && state.session_to_group.contains_key(session_id) {
            return Err(axum::http::StatusCode::CONFLICT);
        }
        state.transport.send(session_id, message_type, data)
    }

    pub(crate) async fn is_group_member(&self, session_id: &str) -> bool {
        self.state
            .read()
            .await
            .session_to_group
            .contains_key(session_id)
    }

    pub(crate) async fn register_websocket(
        &self,
        session_id: String,
        tx: mpsc::Sender<String>,
    ) -> Uuid {
        let mut state = self.state.write().await;
        let connection_id = state.transport.register(session_id.clone(), tx);
        state.disconnect_grace_ids.remove(&session_id);
        debug!(session_id = %session_id, "Registered SyncPlay websocket");
        state.send_to_session(&session_id, "ForceKeepAlive", &15_u64);

        if let Some(group_id) = state.session_to_group.get(&session_id).copied() {
            if let Some(mut group) = state.groups.remove(&group_id) {
                // Reconnecting is not an event in the group's life, only in one
                // member's connection, so leave the group exactly as it was.
                //
                // In particular the queue keeps its `queue_updated_at`. The
                // client ignores a play queue whose `LastUpdate` is not newer
                // than the one it already holds, which is precisely how a
                // redundant resync is meant to be absorbed - and a later
                // timestamp defeats that, so the client reads the snapshot as
                // a new playlist and restarts playback. With a socket that reconnects often, that
                // restarts playback just as often, and every restart's
                // readiness report is broadcast to the whole group.
                //
                // That same check sorts the two kinds of reconnect without the
                // server having to tell them apart: a client that reloaded has
                // no stored timestamp and applies the queue, while one that
                // only lost its socket has an equal or newer one and ignores
                // it. So neither is the member marked buffering nor the group
                // put into `Waiting` here - a client that really did reload
                // reports its own buffering as it loads, which takes the group
                // through `Waiting` by the ordinary path.
                if let Some(member) = group.participants.get_mut(&session_id) {
                    member.is_connected = true;
                    member.last_client_when = None;
                }
                state.send_group_update(
                    vec![session_id.clone()],
                    group_id,
                    GroupUpdateType::GroupJoined,
                    serde_json::to_value(group.to_group_info()).unwrap_or(Value::Null),
                );
                state.send_queue_update_to(
                    &group,
                    PlayQueueUpdateReason::NewPlaylist,
                    vec![session_id.clone()],
                );
                state.send_group_update(
                    vec![session_id.clone()],
                    group_id,
                    GroupUpdateType::StateUpdate,
                    serde_json::to_value(super::models::GroupStateUpdate {
                        state: group.state.clone(),
                        reason: "Reconnect",
                    })
                    .unwrap_or(Value::Null),
                );
                state.groups.insert(group_id, group);
            }
        }

        connection_id
    }

    pub(crate) async fn unregister_websocket_with_grace(
        &self,
        session_id: String,
        connection_id: Uuid,
    ) {
        {
            let mut state = self.state.write().await;
            if !state.transport.unregister(&session_id, connection_id) {
                return;
            }
            let disconnect_grace_id = Uuid::new_v4();
            state
                .disconnect_grace_ids
                .insert(session_id.clone(), disconnect_grace_id);
            if let Some(group_id) = state.session_to_group.get(&session_id).copied() {
                if let Some(mut group) = state.groups.remove(&group_id) {
                    if let Some(member) = group.participants.get_mut(&session_id) {
                        member.is_connected = false;
                    }
                    state.resolve_waiting(&mut group, "Disconnect");
                    state.groups.insert(group_id, group);
                }
            }
            debug!(session_id = %session_id, "Unregistered SyncPlay websocket with reconnect grace");

            let service = self.clone();
            tokio::spawn(async move {
                sleep(WEBSOCKET_DISCONNECT_GRACE).await;
                service
                    .leave_if_still_disconnected(&session_id, disconnect_grace_id)
                    .await;
            });
        }
    }

    async fn leave_if_still_disconnected(&self, session_id: &str, disconnect_grace_id: Uuid) {
        let mut state = self.state.write().await;
        if state.transport.is_connected(session_id) {
            return;
        }
        if state.disconnect_grace_ids.get(session_id) != Some(&disconnect_grace_id) {
            return;
        }
        state.disconnect_grace_ids.remove(session_id);
        debug!(session_id = %session_id, "SyncPlay websocket grace expired; leaving group");
        Self::leave_locked(&mut state, session_id);
    }

    fn make_participant(session: &SessionContext, is_buffering: bool) -> GroupParticipant {
        GroupParticipant {
            user_id: session.user.id.to_string(),
            user_name: session.user.original_username.clone(),
            ping: DEFAULT_PING_MS as u64,
            is_buffering,
            ignore_wait: false,
            is_connected: true,
            last_client_when: None,
            last_correction_for: None,
            has_started: false,
            realignments: 0,
        }
    }

    pub(super) async fn create_group(
        &self,
        session: &SessionContext,
        group_name: String,
    ) -> Option<GroupInfoDto> {
        let group_id = Uuid::new_v4();
        let mut state = self.state.write().await;
        if !state.transport.is_connected(&session.session_id) {
            return None;
        }
        Self::leave_locked(&mut state, &session.session_id);

        let participant = Self::make_participant(session, false);

        let group = SyncPlayGroup {
            group_id,
            group_name,
            state: GroupStateType::Idle,
            participants: HashMap::from([(session.session_id.clone(), participant)]),
            playlist: Vec::new(),
            playing_item_index: None,
            start_position_ticks: 0,
            pending_position_ticks: None,
            position_base_when: Utc::now(),
            is_playing: false,
            shuffle_mode: super::models::GroupShuffleMode::Sorted,
            repeat_mode: super::models::GroupRepeatMode::RepeatNone,
            waiting_resume_playing: false,
            last_updated_at: Utc::now(),
            queue_updated_at: Utc::now(),
        };

        state
            .session_to_group
            .insert(session.session_id.clone(), group_id);
        state.groups.insert(group_id, group.clone());

        info!(
            group_id = %group_id,
            group_name = %group.group_name,
            user = %session.user.original_username,
            session_id = %session.session_id,
            "SyncPlay group created"
        );

        state.send_group_update(
            vec![session.session_id.clone()],
            group_id,
            GroupUpdateType::GroupJoined,
            serde_json::to_value(group.to_group_info()).unwrap_or(Value::Null),
        );

        Some(group.to_group_info())
    }

    pub(super) async fn join_group(
        &self,
        session: &SessionContext,
        group_id: Uuid,
        expected_queue_item_ids: Option<Vec<String>>,
    ) -> bool {
        let mut state = self.state.write().await;
        if !state.transport.is_connected(&session.session_id) {
            return false;
        }
        Self::leave_locked(&mut state, &session.session_id);

        let Some(mut group) = state.groups.remove(&group_id) else {
            state.notify_session(&session.session_id, GroupUpdateType::GroupDoesNotExist);
            return true;
        };

        if expected_queue_item_ids
            .as_ref()
            .is_some_and(|expected| *expected != group.queue_item_ids())
        {
            state.groups.insert(group_id, group);
            state.notify_session(&session.session_id, GroupUpdateType::LibraryAccessDenied);
            return true;
        }

        group.participants.insert(
            session.session_id.clone(),
            Self::make_participant(session, !group.playlist.is_empty()),
        );
        if !group.playlist.is_empty() {
            let now = Utc::now();
            let resume_playing = group.is_playing;
            let position_ticks = group.freeze_at_estimated_position(now);
            group.pending_position_ticks = Some(position_ticks);
            group.state = GroupStateType::Waiting;
            group.waiting_resume_playing = resume_playing;
        }
        group.touch();
        state
            .session_to_group
            .insert(session.session_id.clone(), group_id);

        let username = session.user.original_username.clone();
        state.send_group_update(
            vec![session.session_id.clone()],
            group_id,
            GroupUpdateType::GroupJoined,
            serde_json::to_value(group.to_group_info()).unwrap_or(Value::Null),
        );
        // A client keeps the last queue it saw after leaving, so one that
        // rejoins would ignore the original timestamp. Joining must start
        // playback, so date this copy now - for the joiner alone.
        state.send_queue(
            &group,
            PlayQueueUpdateReason::NewPlaylist,
            vec![session.session_id.clone()],
            group.last_updated_at.max(group.queue_updated_at),
            group.estimated_position_ticks(Utc::now()),
        );
        if group.state == GroupStateType::Waiting {
            if group.waiting_resume_playing {
                state.broadcast_command(
                    &group,
                    SendCommandType::Pause,
                    Some(group.start_position_ticks),
                    0,
                );
            }
            state.broadcast_state_update(&group, "Buffer");
        }

        let existing_members = group
            .participants
            .keys()
            .filter(|session_id| *session_id != &session.session_id)
            .cloned()
            .collect::<Vec<_>>();
        state.send_group_update(
            existing_members,
            group_id,
            GroupUpdateType::UserJoined,
            Value::String(username),
        );

        state.groups.insert(group_id, group);
        info!(
            group_id = %group_id,
            user = %session.user.original_username,
            session_id = %session.session_id,
            "SyncPlay member joined group"
        );
        true
    }

    fn leave_locked(state: &mut SyncPlayState, session_id: &str) {
        state.disconnect_grace_ids.remove(session_id);
        let Some(group_id) = state.session_to_group.remove(session_id) else {
            return;
        };

        if let Some(mut group) = state.groups.remove(&group_id) {
            let username = group
                .participants
                .get(session_id)
                .map(|p| p.user_name.clone())
                .unwrap_or_default();
            group.participants.remove(session_id);
            group.touch();
            state.broadcast_group_update(
                &group,
                GroupUpdateType::UserLeft,
                Value::String(username.clone()),
            );
            state.send_group_update(
                std::iter::once(session_id.to_string()),
                group_id,
                GroupUpdateType::GroupLeft,
                Value::String(group_id.to_string()),
            );
            if !group.participants.is_empty() {
                state.resolve_waiting(&mut group, "Leave");
                state.groups.insert(group_id, group);
                info!(
                    group_id = %group_id,
                    user = %username,
                    session_id = %session_id,
                    "SyncPlay member left group"
                );
            } else {
                info!(
                    group_id = %group_id,
                    user = %username,
                    session_id = %session_id,
                    "SyncPlay member left and group was removed"
                );
            }
        }
    }

    pub(super) async fn leave_group(&self, session: &SessionContext) {
        let mut state = self.state.write().await;
        Self::leave_locked(&mut state, &session.session_id);
    }

    /// Snapshot every group, having first dropped members who are not really
    /// there. A ghost member keeps its group alive and listed, so the listing
    /// is the right place to settle up.
    pub(super) async fn list_group_snapshots(&self) -> Vec<SyncPlayGroup> {
        let mut state = self.state.write().await;
        state.reap_lost_participants();
        state.groups.values().cloned().collect()
    }

    pub(super) async fn with_group_for_session(
        &self,
        session: &SessionContext,
        f: impl FnOnce(&mut SyncPlayGroup, &mut SyncPlayState),
    ) -> bool {
        let mut state = self.state.write().await;
        let Some(group_id) = state.session_to_group.get(&session.session_id).copied() else {
            state.notify_session(&session.session_id, GroupUpdateType::NotInGroup);
            return false;
        };

        let mut group = match state.groups.remove(&group_id) {
            Some(g) => g,
            None => {
                state.notify_session(&session.session_id, GroupUpdateType::NotInGroup);
                return false;
            }
        };

        f(&mut group, &mut state);
        state.groups.insert(group_id, group);
        true
    }

    pub(super) async fn get_group_snapshot_by_id(&self, group_id: Uuid) -> Option<SyncPlayGroup> {
        let state = self.state.read().await;
        state.groups.get(&group_id).cloned()
    }

    pub(super) async fn get_group_snapshot_for_session(
        &self,
        session_id: &str,
    ) -> Option<SyncPlayGroup> {
        let state = self.state.read().await;
        let group_id = state.session_to_group.get(session_id).copied()?;
        state.groups.get(&group_id).cloned()
    }

    pub(super) async fn send_library_access_denied_to_session(&self, session_id: &str) {
        let mut state = self.state.write().await;
        state.notify_session(session_id, GroupUpdateType::LibraryAccessDenied);
    }
}

#[cfg(test)]
mod tests {
    use super::super::models::SyncPlayQueueItem;
    use super::*;
    use crate::{encryption::HashedPassword, user_authorization_service::LocalCredential};
    use tokio::time::{timeout, Duration};

    fn make_user(id: &str, name: &str) -> User {
        User {
            id: id.into(),
            virtual_key: format!("vk-{id}"),
            original_username: name.to_string(),
            local_credential: LocalCredential::Password(HashedPassword::from_hashed(
                "0".repeat(64),
            )),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn make_session(user: User, device: &str) -> SessionContext {
        SessionContext {
            session_id: format!("{}:{}", user.id, device),
            user,
        }
    }

    async fn recv_json(rx: &mut mpsc::Receiver<String>) -> serde_json::Value {
        let msg = timeout(Duration::from_millis(1000), rx.recv())
            .await
            .expect("timed out waiting for websocket message")
            .expect("channel closed unexpectedly");
        serde_json::from_str(&msg).expect("invalid json message")
    }

    async fn recv_many(rx: &mut mpsc::Receiver<String>, max: usize) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for _ in 0..max {
            match timeout(Duration::from_millis(150), rx.recv()).await {
                Ok(Some(msg)) => {
                    out.push(serde_json::from_str(&msg).expect("invalid json message"))
                }
                _ => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn test_group_lifecycle_uses_jellyswarrm_users() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, _rx1) = mpsc::channel::<String>(64);
        let (tx2, _rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        assert_eq!(group.participants, vec!["alice".to_string()]);

        service.join_group(&s2, group.group_id, None).await;
        let joined = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing")
            .to_group_info();
        assert!(joined.participants.contains(&"alice".to_string()));
        assert!(joined.participants.contains(&"bob".to_string()));

        service.leave_group(&s1).await;
        let after_leave = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing")
            .to_group_info();
        assert_eq!(after_leave.participants, vec!["bob".to_string()]);

        service.leave_group(&s2).await;
        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn test_queue_media_ids_and_playlist_ids() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, _rx) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");

        let ok = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![
                    SyncPlayQueueItem {
                        item_id: "virtual-media-a".to_string(),
                        playlist_item_id: Uuid::new_v4(),
                    },
                    SyncPlayQueueItem {
                        item_id: "virtual-media-b".to_string(),
                        playlist_item_id: Uuid::new_v4(),
                    },
                ];
                g.playing_item_index = Some(0);
            })
            .await;
        assert!(ok);

        let state = service.state.read().await;
        let g = state.groups.get(&group.group_id).expect("group missing");
        assert_eq!(g.playlist[0].item_id, "virtual-media-a");
        assert_eq!(g.playlist[1].item_id, "virtual-media-b");
        assert_ne!(g.playlist[0].playlist_item_id, Uuid::nil());
        assert_ne!(g.playlist[1].playlist_item_id, Uuid::nil());
        assert_ne!(
            g.playlist[0].playlist_item_id,
            g.playlist[1].playlist_item_id
        );
    }

    #[tokio::test]
    async fn test_websocket_envelopes_for_commands_and_updates() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let keepalive = recv_json(&mut rx).await;
        assert_eq!(keepalive["MessageType"], "ForceKeepAlive");

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let joined = recv_json(&mut rx).await;
        assert_eq!(joined["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(joined["Data"]["Type"], "GroupJoined");

        let ok = service
            .with_group_for_session(&s1, |g, sync_state| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.start_position_ticks = 123;
                g.state = GroupStateType::Paused;
                g.touch();
                sync_state.broadcast_command(g, SendCommandType::Pause, Some(123), 0);
                sync_state.broadcast_state_update(g, "Pause");
            })
            .await;
        assert!(ok);

        let m1 = recv_json(&mut rx).await;
        let m2 = recv_json(&mut rx).await;
        let messages = [m1, m2];
        assert!(messages
            .iter()
            .any(|m| m["MessageType"] == "SyncPlayCommand"
                && m["Data"]["Command"] == "Pause"
                && m["Data"]["PositionTicks"] == 123));
        assert!(messages.iter().any(
            |m| m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "StateUpdate"
        ));

        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_not_in_group_update_is_emitted() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;

        let ok = service.with_group_for_session(&s1, |_g, _| {}).await;
        assert!(!ok);

        let not_in_group = recv_json(&mut rx).await;
        assert_eq!(not_in_group["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(not_in_group["Data"]["Type"], "NotInGroup");
    }

    #[tokio::test]
    async fn test_group_scoped_notification_uses_current_group_id() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx).await;

        let session_id = s1.session_id.clone();
        let ok = service
            .with_group_for_session(&s1, move |g, sync_state| {
                sync_state.notify_session_for_group(
                    &session_id,
                    g.group_id,
                    GroupUpdateType::LibraryAccessDenied,
                );
            })
            .await;
        assert!(ok);

        let access_denied = recv_json(&mut rx).await;
        assert_eq!(access_denied["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(access_denied["Data"]["Type"], "LibraryAccessDenied");
        assert_eq!(access_denied["Data"]["GroupId"], group.group_id.to_string());
    }

    #[tokio::test]
    async fn test_websocket_disconnect_keeps_group_during_grace() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        let connection_id = service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx).await;

        service
            .unregister_websocket_with_grace(s1.session_id.clone(), connection_id)
            .await;
        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_stale_websocket_close_does_not_unregister_reconnect() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        let old_connection_id = service.register_websocket(s1.session_id.clone(), tx1).await;
        let _ = recv_json(&mut rx1).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        service.register_websocket(s1.session_id.clone(), tx2).await;
        service
            .unregister_websocket_with_grace(s1.session_id.clone(), old_connection_id)
            .await;
        service
            .state
            .read()
            .await
            .transport
            .send(&s1.session_id, "KeepAlive", &Value::Null)
            .unwrap();

        let messages = recv_many(&mut rx2, 6).await;
        assert!(messages.iter().any(|m| m["MessageType"] == "KeepAlive"));
        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_stale_disconnect_grace_does_not_remove_later_disconnect() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        let first_connection_id = service.register_websocket(s1.session_id.clone(), tx1).await;
        let _ = recv_json(&mut rx1).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        service
            .unregister_websocket_with_grace(s1.session_id.clone(), first_connection_id)
            .await;
        let first_grace_id = {
            let state = service.state.read().await;
            *state
                .disconnect_grace_ids
                .get(&s1.session_id)
                .expect("disconnect grace missing")
        };

        let second_connection_id = service.register_websocket(s1.session_id.clone(), tx2).await;
        let _ = recv_many(&mut rx2, 6).await;
        service
            .unregister_websocket_with_grace(s1.session_id.clone(), second_connection_id)
            .await;

        service
            .leave_if_still_disconnected(&s1.session_id, first_grace_id)
            .await;

        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_reconnect_receives_group_and_queue_snapshot() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx1).await;
        let _ = recv_json(&mut rx1).await;
        service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
            })
            .await;

        service.register_websocket(s1.session_id.clone(), tx2).await;

        let messages = recv_many(&mut rx2, 6).await;
        assert!(messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "GroupJoined"
        }));
        assert!(messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "PlayQueue"
        }));
    }

    #[tokio::test]
    async fn test_disconnect_resolves_waiting_when_remaining_members_ready() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        let s1_connection_id = service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        service.join_group(&s2, group.group_id, None).await;
        let _ = recv_many(&mut rx1, 8).await;
        let _ = recv_many(&mut rx2, 8).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Waiting;
                g.waiting_resume_playing = true;
                g.pending_position_ticks = Some(500);
                for p in g.participants.values_mut() {
                    p.is_buffering = true;
                }
                g.participants
                    .get_mut(&s2.session_id)
                    .expect("member missing")
                    .is_buffering = false;
            })
            .await;

        service
            .unregister_websocket_with_grace(s1.session_id.clone(), s1_connection_id)
            .await;

        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing");
        assert_eq!(snapshot.state, GroupStateType::Playing);
    }

    #[tokio::test]
    async fn test_leave_resolves_waiting_when_remaining_members_ready() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        service.join_group(&s2, group.group_id, None).await;
        let _ = recv_many(&mut rx1, 8).await;
        let _ = recv_many(&mut rx2, 8).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Waiting;
                g.waiting_resume_playing = true;
                g.pending_position_ticks = Some(500);
                for p in g.participants.values_mut() {
                    p.is_buffering = true;
                }
                g.participants
                    .get_mut(&s2.session_id)
                    .expect("member missing")
                    .is_buffering = false;
            })
            .await;

        service.leave_group(&s1).await;

        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing");
        assert_eq!(snapshot.state, GroupStateType::Playing);
    }

    #[tokio::test]
    async fn test_waiting_ready_all_ready_emits_delayed_unpause() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        service.join_group(&s2, group.group_id, None).await;
        let _ = recv_many(&mut rx1, 8).await;
        let _ = recv_many(&mut rx2, 8).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Waiting;
                g.waiting_resume_playing = true;
                g.start_position_ticks = 777;
                for p in g.participants.values_mut() {
                    p.is_buffering = true;
                }
                if let Some(p) = g.participants.get_mut(&s1.session_id) {
                    p.ping = 50;
                }
                if let Some(p) = g.participants.get_mut(&s2.session_id) {
                    p.ping = 300;
                }
            })
            .await;

        let _ = service
            .with_group_for_session(&s1, |g, sync_state| {
                g.participants
                    .get_mut(&s1.session_id)
                    .expect("member missing")
                    .is_buffering = false;
                sync_state.resolve_waiting(g, "Ready");
            })
            .await;

        let _ = service
            .with_group_for_session(&s2, |g, sync_state| {
                g.participants
                    .get_mut(&s2.session_id)
                    .expect("member missing")
                    .is_buffering = false;
                sync_state.resolve_waiting(g, "Ready");
            })
            .await;

        let msgs = recv_many(&mut rx1, 8).await;
        let cmd = msgs
            .iter()
            .find(|m| m["MessageType"] == "SyncPlayCommand" && m["Data"]["Command"] == "Unpause")
            .expect("expected unpause command");
        let when =
            DateTime::parse_from_rfc3339(cmd["Data"]["When"].as_str().expect("When missing"))
                .expect("invalid When timestamp");
        let emitted = DateTime::parse_from_rfc3339(
            cmd["Data"]["EmittedAt"]
                .as_str()
                .expect("EmittedAt missing"),
        )
        .expect("invalid EmittedAt timestamp");
        let delay_ms = (when - emitted).num_milliseconds();
        assert!(
            delay_ms >= 500,
            "expected delayed unpause, got {delay_ms}ms"
        );
    }

    #[tokio::test]
    async fn test_join_sends_queue_snapshot_to_joiner() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
            })
            .await;

        service.join_group(&s2, group.group_id, None).await;
        let msgs = recv_many(&mut rx2, 8).await;
        assert!(msgs
            .iter()
            .any(|m| m["MessageType"] == "SyncPlayGroupUpdate"
                && m["Data"]["Type"] == "PlayQueue"
                && m["Data"]["Data"]["Reason"] == "NewPlaylist"));

        let _ = recv_many(&mut rx1, 8).await;
    }

    #[tokio::test]
    async fn test_joiner_does_not_receive_user_joined_before_group_joined() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        service.join_group(&s2, group.group_id, None).await;

        let joiner_messages = recv_many(&mut rx2, 8).await;
        assert!(joiner_messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "GroupJoined"
        }));
        assert!(!joiner_messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "UserJoined"
        }));

        let existing_member_messages = recv_many(&mut rx1, 8).await;
        assert!(existing_member_messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate"
                && m["Data"]["Type"] == "UserJoined"
                && m["Data"]["Data"] == "bob"
        }));
    }

    #[tokio::test]
    async fn test_empty_queue_snapshot_uses_minus_one_playing_item_index() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx).await;

        let _ = service
            .with_group_for_session(&s1, |g, sync_state| {
                g.playlist.clear();
                g.playing_item_index = None;
                g.touch();
                sync_state.send_queue_update_to(
                    g,
                    PlayQueueUpdateReason::NewPlaylist,
                    vec![s1.session_id.clone()],
                );
            })
            .await;

        let queue_update = recv_json(&mut rx).await;
        assert_eq!(queue_update["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(queue_update["Data"]["Type"], "PlayQueue");
        assert_eq!(
            queue_update["Data"]["Data"]["Playlist"],
            serde_json::json!([])
        );
        assert_eq!(queue_update["Data"]["Data"]["PlayingItemIndex"], -1);

        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_create_group_requires_websocket_connection() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");

        let group = service.create_group(&s1, "party".to_string()).await;
        assert!(group.is_none());
    }

    #[tokio::test]
    async fn test_join_group_requires_websocket_connection() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, _rx1) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");

        let joined = service.join_group(&s2, group.group_id, None).await;
        assert!(!joined);

        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing");
        assert_eq!(snapshot.participants.len(), 1);
    }

    /// A socket task that is cancelled rather than closed never reaches
    /// `unregister_websocket_with_grace`, so the hub's sender dies while the
    /// member's cached `is_connected` flag still says `true`. Reproduce that
    /// exact state by dropping the receiver and leaving the hub entry behind.
    fn lose_socket_without_cleanup(rx: mpsc::Receiver<String>) {
        drop(rx);
    }

    async fn group_of_two_mid_buffer(
        service: &SyncPlayService,
        s1: &SessionContext,
        s2: &SessionContext,
    ) -> Uuid {
        let group = service
            .create_group(s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        service.join_group(s2, group.group_id, None).await;
        let _ = service
            .with_group_for_session(s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Waiting;
                g.waiting_resume_playing = true;
                for p in g.participants.values_mut() {
                    p.is_buffering = true;
                }
            })
            .await;
        group.group_id
    }

    #[tokio::test]
    async fn test_lost_socket_does_not_hold_the_group_in_waiting() {
        let hub = ConnectionHub::default();
        let service = SyncPlayService::with_transport(hub.clone());
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;

        let group_id = group_of_two_mid_buffer(&service, &s1, &s2).await;
        let _ = recv_many(&mut rx1, 16).await;

        lose_socket_without_cleanup(rx2);
        assert!(
            !hub.is_connected(&s2.session_id),
            "the hub should see the dead sender"
        );
        let snapshot = service
            .get_group_snapshot_by_id(group_id)
            .await
            .expect("group missing");
        assert!(
            snapshot.participants[&s2.session_id].is_connected,
            "the cached flag is what goes stale; without it there is nothing to fix"
        );

        // alice reports ready. She is the only member who can still answer,
        // so the group has to proceed on her word alone.
        let _ = service
            .with_group_for_session(&s1, |g, sync_state| {
                g.participants
                    .get_mut(&s1.session_id)
                    .expect("member missing")
                    .is_buffering = false;
                sync_state.resolve_waiting(g, "Ready");
            })
            .await;

        let snapshot = service
            .get_group_snapshot_by_id(group_id)
            .await
            .expect("group missing");
        assert_eq!(
            snapshot.state,
            GroupStateType::Playing,
            "a member who cannot answer must not hold the group in Waiting"
        );
        let msgs = recv_many(&mut rx1, 8).await;
        assert!(
            msgs.iter().any(|m| m["MessageType"] == "SyncPlayCommand"
                && m["Data"]["Command"] == "Unpause"),
            "expected alice to be unpaused, got {msgs:?}"
        );
    }

    #[tokio::test]
    async fn test_lost_member_is_dropped_from_the_group_listing() {
        let hub = ConnectionHub::default();
        let service = SyncPlayService::with_transport(hub.clone());
        let s1 = make_session(make_user("u1", "alice"), "web");

        let (tx1, rx1) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        assert_eq!(
            service.list_group_snapshots().await.len(),
            1,
            "the group should be listed while alice is really there"
        );

        lose_socket_without_cleanup(rx1);

        assert!(
            service.list_group_snapshots().await.is_empty(),
            "a group whose only member is gone must not stay listed"
        );
        assert!(
            !service.is_group_member(&s1.session_id).await,
            "the membership should be released along with the group"
        );
        assert!(
            service
                .get_group_snapshot_by_id(group.group_id)
                .await
                .is_none(),
            "the group itself should be gone, not just hidden"
        );
    }

    /// Reconnecting must leave the group's `queue_updated_at` alone, because
    /// that timestamp is how the client recognises a play queue it already
    /// holds and declines to act on it. Bump it and every reconnect reads as a
    /// new playlist, so the client restarts playback - and with a socket that
    /// reconnects often it restarts that often, broadcasting a readiness report
    /// to the whole group each time.
    #[tokio::test]
    async fn test_reconnect_does_not_restamp_the_queue() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");

        let settled = DateTime::parse_from_rfc3339("2026-11-09T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc);
        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Playing;
                g.is_playing = true;
                g.pending_position_ticks = None;
                for member in g.participants.values_mut() {
                    member.is_buffering = false;
                }
                g.queue_updated_at = settled;
                g.set_position(600_000_000, Utc::now());
                g.last_updated_at = Utc::now();
            })
            .await;
        let _ = recv_many(&mut rx1, 16).await;

        // The socket comes back. Nothing about the group has changed.
        let (tx2, mut rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx2).await;

        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing");
        assert_eq!(
            snapshot.queue_updated_at, settled,
            "a reconnect must not restamp the queue"
        );
        assert_eq!(
            snapshot.state,
            GroupStateType::Playing,
            "a reconnect must not put a playing group back into Waiting"
        );
        assert!(
            !snapshot.participants[&s1.session_id].is_buffering,
            "a reconnect must not mark a playing member as buffering"
        );

        let msgs = recv_many(&mut rx2, 16).await;
        let queue = msgs
            .iter()
            .find(|m| m["Data"]["Data"]["Playlist"].is_array())
            .expect("expected a play queue snapshot on reconnect");
        let last_update = queue["Data"]["Data"]["LastUpdate"]
            .as_str()
            .expect("LastUpdate missing");
        let last_update = DateTime::parse_from_rfc3339(last_update)
            .expect("invalid LastUpdate")
            .with_timezone(&Utc);
        assert_eq!(
            last_update, settled,
            "the resent queue must carry its original timestamp so the client can ignore it"
        );

        // A client that lost its queue starts at StartPositionTicks plus the
        // time since LastUpdate, which has to land where the group is now:
        // sixty seconds in, however long ago the queue was set.
        let start = queue["Data"]["Data"]["StartPositionTicks"]
            .as_i64()
            .expect("StartPositionTicks missing");
        let resumed_at = start + (Utc::now() - last_update).num_milliseconds() * 10_000;
        assert!(
            (600_000_000..650_000_000).contains(&resumed_at),
            "a reloaded client would resume at {resumed_at} ticks"
        );
    }
}
