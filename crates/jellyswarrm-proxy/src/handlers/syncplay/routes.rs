//! Axum handlers for SyncPlay HTTP and websocket endpoints.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::{Duration, Utc};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::AppState;

use super::models::*;
use super::service::SessionContext;

/// Tell a client that reported against the wrong item which item the group is
/// actually on, and say whether its report was answered that way.
///
/// A client reports readiness carrying the item it was playing, so a mismatch
/// is routine mid-transition and is **not** by itself proof that the client is
/// lost. Re-sending the queue on every report is therefore a trap: the client
/// treats a `PlayQueue` update as "load this and play", so it tears playback
/// down, starts over, reports the same stale id, and gets corrected again -
/// about once a second, forever. Worse, answering the report this way discards
/// it, so that member never becomes ready and the whole group stays in
/// `Waiting` behind it.
///
/// So correct a given mismatch once. If the client reports the same stale id
/// again, the correction plainly did not help, and recording its readiness is
/// far better than restarting it a second time.
fn try_send_playlist_correction(
    group: &mut SyncPlayGroup,
    sync_state: &mut super::service::SyncPlayState,
    expected_playlist_item_id: Option<Uuid>,
    session_id: &str,
) -> bool {
    let Some(expected) = expected_playlist_item_id else {
        return false;
    };

    let Some(current) = group
        .playing_item_index
        .and_then(|idx| group.playlist.get(idx))
        .map(|item| item.playlist_item_id)
    else {
        return false;
    };
    if current == expected {
        return false;
    }

    if group
        .participants
        .get(session_id)
        .is_some_and(|member| member.last_correction_for == Some(expected))
    {
        debug!(
            group_id = %group.group_id,
            session_id = %session_id,
            %expected,
            %current,
            "SyncPlay client still reports a stale item after a correction; taking the report anyway"
        );
        return false;
    }

    if let Some(member) = group.participants.get_mut(session_id) {
        member.last_correction_for = Some(expected);
    }
    debug!(
        group_id = %group.group_id,
        session_id = %session_id,
        %expected,
        %current,
        "Correcting a SyncPlay client's current item"
    );
    sync_state.send_queue_update_to(
        group,
        PlayQueueUpdateReason::SetCurrentItem,
        vec![session_id.to_string()],
    );
    true
}

fn sanitize_client_when(when: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    let now = Utc::now();
    let max_future = now + Duration::seconds(2);
    if when > max_future {
        max_future
    } else {
        when
    }
}

fn is_stale_client_update(
    last_client_when: Option<chrono::DateTime<Utc>>,
    when: chrono::DateTime<Utc>,
) -> bool {
    last_client_when
        .map(|last| when + Duration::milliseconds(500) < last)
        .unwrap_or(false)
}

fn client_position_ticks(position_ticks: i64) -> i64 {
    position_ticks.max(0)
}

async fn deny_library_access(
    state: &AppState,
    session: &SessionContext,
    log_message: &'static str,
) {
    warn!(
        session_id = %session.session_id,
        user_id = %session.user.id,
        "{}",
        log_message
    );
    state
        .syncplay
        .send_library_access_denied_to_session(&session.session_id)
        .await;
}

async fn users_have_library_access_to_items(
    state: &AppState,
    user_ids: &[String],
    item_ids: &[String],
) -> Result<bool, StatusCode> {
    for user_id in user_ids {
        if !crate::sessions::user_has_media_access(state, user_id, item_ids, None).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn group_has_library_access(
    state: &AppState,
    group: &SyncPlayGroup,
    item_ids: &[String],
) -> Result<bool, StatusCode> {
    let user_ids = group
        .participants
        .values()
        .map(|participant| participant.user_id.clone())
        .collect::<Vec<_>>();
    users_have_library_access_to_items(state, &user_ids, item_ids).await
}

async fn user_has_library_access(
    state: &AppState,
    user_id: &str,
    item_ids: &[String],
) -> Result<bool, StatusCode> {
    users_have_library_access_to_items(state, &[user_id.to_string()], item_ids).await
}

pub async fn create_group(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<NewGroupRequestDto>,
) -> Result<Json<GroupInfoDto>, StatusCode> {
    let Some(group) = state
        .syncplay
        .create_group(&session, payload.group_name)
        .await
    else {
        refuse_without_socket(&state, &session, "create").await;
        return Err(StatusCode::CONFLICT);
    };
    Ok(Json(group))
}

pub async fn join_group(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<JoinGroupRequestDto>,
) -> Result<StatusCode, StatusCode> {
    let mut expected_queue_item_ids = None;
    if let Some(group) = state
        .syncplay
        .get_group_snapshot_by_id(payload.group_id)
        .await
    {
        let queue_item_ids = group.queue_item_ids();
        if !user_has_library_access(&state, &session.user.id, &queue_item_ids).await? {
            deny_library_access(
                &state,
                &session,
                "SyncPlay join denied due to library access",
            )
            .await;
            return Ok(StatusCode::NO_CONTENT);
        }
        expected_queue_item_ids = Some(queue_item_ids);
    }

    if !state
        .syncplay
        .join_group(&session, payload.group_id, expected_queue_item_ids)
        .await
    {
        refuse_without_socket(&state, &session, "join").await;
        return Ok(StatusCode::CONFLICT);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// The client shows nothing useful for this refusal, so the log has to.
async fn refuse_without_socket(state: &AppState, session: &SessionContext, action: &'static str) {
    warn!(
        session_id = %session.session_id,
        user = %session.user.original_username,
        action,
        "SyncPlay refused: this client has no websocket open under its session"
    );
    crate::sessions::release_unidentified_sockets(state, session).await;
}

pub async fn leave_group(
    State(state): State<AppState>,
    session: SessionContext,
) -> Result<StatusCode, StatusCode> {
    info!("SyncPlay leave requested");
    state.syncplay.leave_group(&session).await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_groups(
    State(state): State<AppState>,
    session: SessionContext,
) -> Result<Json<Vec<GroupInfoDto>>, StatusCode> {
    // The client lists groups on opening the menu, just before it can join one.
    crate::sessions::release_unidentified_sockets(&state, &session).await;
    let groups = state.syncplay.list_group_snapshots().await;
    let mut visible_groups = Vec::new();
    for group in groups {
        if user_has_library_access(&state, &session.user.id, &group.queue_item_ids()).await? {
            visible_groups.push(group.to_group_info());
        }
    }
    debug!(
        session_id = %session.session_id,
        user_id = %session.user.id,
        visible_count = visible_groups.len(),
        "SyncPlay list groups"
    );
    Ok(Json(visible_groups))
}

pub async fn get_group(
    State(state): State<AppState>,
    session: SessionContext,
    Path(group_id): Path<String>,
) -> Result<impl IntoResponse, StatusCode> {
    let group_id = Uuid::from_str(&group_id).map_err(|_| StatusCode::NOT_FOUND)?;
    let Some(group) = state.syncplay.get_group_snapshot_by_id(group_id).await else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if !user_has_library_access(&state, &session.user.id, &group.queue_item_ids()).await? {
        debug!(
            session_id = %session.session_id,
            user_id = %session.user.id,
            group_id = %group_id,
            "SyncPlay group lookup denied due to library access"
        );
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    Ok((StatusCode::OK, Json(group.to_group_info())).into_response())
}

pub async fn set_new_queue(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<PlayRequestDto>,
) -> Result<StatusCode, StatusCode> {
    let mut expected_participants = None;
    if let Some(group) = state
        .syncplay
        .get_group_snapshot_for_session(&session.session_id)
        .await
    {
        if !group_has_library_access(&state, &group, &payload.playing_queue).await? {
            deny_library_access(
                &state,
                &session,
                "SyncPlay SetNewQueue denied due to library access",
            )
            .await;
            return Ok(StatusCode::NO_CONTENT);
        }
        expected_participants = Some(group.participants.keys().cloned().collect::<HashSet<_>>());
    }

    let session_id = session.session_id.clone();
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            if expected_participants
                .as_ref()
                .is_some_and(|expected| *expected != group.participants.keys().cloned().collect())
            {
                sync_state.notify_session_for_group(
                    &session_id,
                    group.group_id,
                    GroupUpdateType::LibraryAccessDenied,
                );
                return;
            }
            info!(
                group_id = %group.group_id,
                item_count = payload.playing_queue.len(),
                start_position_ticks = payload.start_position_ticks,
                "SyncPlay set new queue"
            );
            group.playlist = payload
                .playing_queue
                .into_iter()
                .map(|item_id| SyncPlayQueueItem {
                    item_id,
                    playlist_item_id: Uuid::new_v4(),
                })
                .collect();
            group.playing_item_index = if group.playlist.is_empty() {
                None
            } else {
                Some(payload.playing_item_position.min(group.playlist.len() - 1))
            };
            let now = Utc::now();
            group.set_position(payload.start_position_ticks, now);
            group.pending_position_ticks = Some(group.start_position_ticks);
            group.is_playing = true;
            if group.playlist.is_empty() {
                group.state = GroupStateType::Idle;
                group.is_playing = false;
                group.set_position(0, now);
                group.pending_position_ticks = None;
                group.waiting_resume_playing = false;
            } else {
                group.transition_to_waiting(true);
            }
            group.touch_queue();

            sync_state.broadcast_queue_update(group, PlayQueueUpdateReason::NewPlaylist);
            if group.playlist.is_empty() {
                sync_state.broadcast_command(group, SendCommandType::Stop, None, 0);
                sync_state.broadcast_state_update(group, "Stop");
            } else {
                sync_state.broadcast_state_update(group, "Play");
            }
        })
        .await;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn set_playlist_item(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<SetPlaylistItemRequestDto>,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            if let Some(index) = group
                .playlist
                .iter()
                .position(|item| item.playlist_item_id == payload.playlist_item_id)
            {
                info!(
                    group_id = %group.group_id,
                    playlist_item_id = %payload.playlist_item_id,
                    new_index = index,
                    "SyncPlay set current playlist item"
                );
                group.playing_item_index = Some(index);
                group.set_position(0, Utc::now());
                group.pending_position_ticks = Some(0);
                group.transition_to_waiting(group.is_playing);
                group.touch_queue();
                sync_state.broadcast_queue_update(group, PlayQueueUpdateReason::SetCurrentItem);
                sync_state.broadcast_state_update(group, "SetPlaylistItem");
            }
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_from_playlist(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<RemoveFromPlaylistRequestDto>,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            if payload.clear_playlist {
                info!(
                    group_id = %group.group_id,
                    "SyncPlay clear playlist"
                );
                group.playlist.clear();
                group.playing_item_index = None;
                group.state = GroupStateType::Idle;
                group.is_playing = false;
                group.waiting_resume_playing = false;
                group.set_position(0, Utc::now());
                group.pending_position_ticks = None;
                group.touch_queue();
                sync_state.broadcast_queue_update(group, PlayQueueUpdateReason::RemoveItems);
                sync_state.broadcast_command(group, SendCommandType::Stop, None, 0);
                sync_state.broadcast_state_update(group, "RemoveFromPlaylist");
                return;
            }

            let to_remove: HashSet<Uuid> = payload.playlist_item_ids.into_iter().collect();
            info!(
                group_id = %group.group_id,
                removed_count = to_remove.len(),
                "SyncPlay remove items from playlist"
            );
            let old_current = group.playing_item_index.and_then(|i| group.playlist.get(i));
            let old_current_id = old_current.map(|item| item.playlist_item_id);

            group
                .playlist
                .retain(|item| !to_remove.contains(&item.playlist_item_id));

            if payload.clear_playing_item {
                group.playing_item_index = None;
            } else if let Some(current_id) = old_current_id {
                group.playing_item_index = group
                    .playlist
                    .iter()
                    .position(|item| item.playlist_item_id == current_id);
            }

            if group.playlist.is_empty() {
                group.state = GroupStateType::Idle;
                group.is_playing = false;
                group.waiting_resume_playing = false;
                group.set_position(0, Utc::now());
                group.pending_position_ticks = None;
            }
            group.touch_queue();
            sync_state.broadcast_queue_update(group, PlayQueueUpdateReason::RemoveItems);
            if group.playlist.is_empty() {
                sync_state.broadcast_command(group, SendCommandType::Stop, None, 0);
                sync_state.broadcast_state_update(group, "Stop");
            }
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn move_playlist_item(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<MovePlaylistItemRequestDto>,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            if let Some(current_index) = group
                .playlist
                .iter()
                .position(|item| item.playlist_item_id == payload.playlist_item_id)
            {
                info!(
                    group_id = %group.group_id,
                    playlist_item_id = %payload.playlist_item_id,
                    from_index = current_index,
                    to_index = payload.new_index,
                    "SyncPlay move playlist item"
                );
                let current_item_id = group
                    .playing_item_index
                    .and_then(|index| group.playlist.get(index))
                    .map(|item| item.playlist_item_id);
                let item = group.playlist.remove(current_index);
                let target = payload.new_index.min(group.playlist.len());
                group.playlist.insert(target, item);
                if let Some(current_item_id) = current_item_id {
                    group.playing_item_index = group
                        .playlist
                        .iter()
                        .position(|item| item.playlist_item_id == current_item_id);
                }
                group.touch_queue();
                sync_state.broadcast_queue_update(group, PlayQueueUpdateReason::MoveItem);
            }
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn queue_items(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<QueueRequestDto>,
) -> Result<StatusCode, StatusCode> {
    let mut expected_participants = None;
    if let Some(group) = state
        .syncplay
        .get_group_snapshot_for_session(&session.session_id)
        .await
    {
        if !group_has_library_access(&state, &group, &payload.item_ids).await? {
            deny_library_access(
                &state,
                &session,
                "SyncPlay Queue denied due to library access",
            )
            .await;
            return Ok(StatusCode::NO_CONTENT);
        }
        expected_participants = Some(group.participants.keys().cloned().collect::<HashSet<_>>());
    }

    let session_id = session.session_id.clone();
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            if expected_participants
                .as_ref()
                .is_some_and(|expected| *expected != group.participants.keys().cloned().collect())
            {
                sync_state.notify_session_for_group(
                    &session_id,
                    group.group_id,
                    GroupUpdateType::LibraryAccessDenied,
                );
                return;
            }
            let mode = payload.mode;
            info!(
                group_id = %group.group_id,
                item_count = payload.item_ids.len(),
                mode = ?mode,
                "SyncPlay queue items"
            );
            let mut new_items: Vec<SyncPlayQueueItem> = payload
                .item_ids
                .into_iter()
                .map(|item_id| SyncPlayQueueItem {
                    item_id,
                    playlist_item_id: Uuid::new_v4(),
                })
                .collect();

            match mode {
                GroupQueueMode::Queue => group.playlist.append(&mut new_items),
                GroupQueueMode::QueueNext => {
                    let insert_at = group.playing_item_index.map(|idx| idx + 1).unwrap_or(0);
                    for (offset, item) in new_items.into_iter().enumerate() {
                        group.playlist.insert(insert_at + offset, item);
                    }
                }
            }

            if group.playing_item_index.is_none() && !group.playlist.is_empty() {
                group.playing_item_index = Some(0);
            }
            group.touch_queue();
            sync_state.broadcast_queue_update(
                group,
                match mode {
                    GroupQueueMode::Queue => PlayQueueUpdateReason::Queue,
                    GroupQueueMode::QueueNext => PlayQueueUpdateReason::QueueNext,
                },
            );
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn unpause(
    State(state): State<AppState>,
    session: SessionContext,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, |group, sync_state| {
            info!(
                group_id = %group.group_id,
                "SyncPlay unpause requested"
            );
            let delay_ms = group.ping_delay_ms();
            group.state = GroupStateType::Playing;
            group.is_playing = true;
            group.waiting_resume_playing = true;
            group.pending_position_ticks = None;
            group.position_base_when = Utc::now() + Duration::milliseconds(delay_ms.max(0));
            group.touch();
            sync_state.broadcast_command(
                group,
                SendCommandType::Unpause,
                Some(group.start_position_ticks),
                delay_ms,
            );
            sync_state.broadcast_state_update(group, "Unpause");
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn pause(
    State(state): State<AppState>,
    session: SessionContext,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, |group, sync_state| {
            info!(
                group_id = %group.group_id,
                "SyncPlay pause requested"
            );
            let now = Utc::now();
            let position_ticks = group.freeze_at_estimated_position(now);
            group.state = GroupStateType::Paused;
            group.is_playing = false;
            group.waiting_resume_playing = false;
            group.pending_position_ticks = None;
            group.touch();
            sync_state.broadcast_command(group, SendCommandType::Pause, Some(position_ticks), 0);
            sync_state.broadcast_state_update(group, "Pause");
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn stop(
    State(state): State<AppState>,
    session: SessionContext,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, |group, sync_state| {
            info!(
                group_id = %group.group_id,
                "SyncPlay stop requested"
            );
            group.state = GroupStateType::Idle;
            group.is_playing = false;
            group.waiting_resume_playing = false;
            group.set_position(0, Utc::now());
            group.pending_position_ticks = None;
            group.touch();
            sync_state.broadcast_command(group, SendCommandType::Stop, None, 0);
            sync_state.broadcast_state_update(group, "Stop");
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn seek(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<SeekRequestDto>,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            info!(
                group_id = %group.group_id,
                position_ticks = payload.position_ticks,
                "SyncPlay seek requested"
            );
            group.set_position(payload.position_ticks.max(0), Utc::now());
            group.pending_position_ticks = Some(group.start_position_ticks);
            group.transition_to_waiting(group.is_playing);
            group.touch();
            sync_state.broadcast_command(
                group,
                SendCommandType::Seek,
                Some(group.start_position_ticks),
                0,
            );
            sync_state.broadcast_state_update(group, "Seek");
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn buffering(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<BufferRequestDto>,
) -> Result<StatusCode, StatusCode> {
    let session_id = session.session_id.clone();
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            let when = sanitize_client_when(payload.when);
            if try_send_playlist_correction(
                group,
                sync_state,
                payload.playlist_item_id,
                &session_id,
            ) {
                return;
            }
            if let Some(member) = group.participants.get_mut(&session_id) {
                if is_stale_client_update(member.last_client_when, when) {
                    debug!(
                        group_id = %group.group_id,
                        session_id = %session_id,
                        "Ignoring stale SyncPlay buffering update"
                    );
                    return;
                }
                member.last_client_when = Some(when);
                member.is_buffering = true;
            }
            debug!(
                group_id = %group.group_id,
                playlist_item_id = ?payload.playlist_item_id,
                position_ticks = payload.position_ticks,
                "SyncPlay buffering update"
            );
            let client_position = client_position_ticks(payload.position_ticks);
            let entering_waiting = group.state != GroupStateType::Waiting;
            let was_playing = group.state == GroupStateType::Playing && group.is_playing;
            if group.pending_position_ticks.is_none() {
                let pending_position = if was_playing {
                    group.freeze_at_estimated_position(Utc::now())
                } else {
                    client_position
                };
                group.pending_position_ticks = Some(pending_position);
            }
            group.is_playing = was_playing || payload.is_playing;
            if entering_waiting {
                group.state = GroupStateType::Waiting;
                group.waiting_resume_playing = was_playing || payload.is_playing;
            }
            if when > group.last_updated_at {
                group.last_updated_at = when;
            }
            group.touch();
            if entering_waiting && was_playing {
                sync_state.broadcast_command(
                    group,
                    SendCommandType::Pause,
                    Some(group.start_position_ticks),
                    0,
                );
            }
            sync_state.broadcast_state_update(group, "Buffer");
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn ready(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<BufferRequestDto>,
) -> Result<StatusCode, StatusCode> {
    let session_id = session.session_id.clone();
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            let when = sanitize_client_when(payload.when);
            if try_send_playlist_correction(
                group,
                sync_state,
                payload.playlist_item_id,
                &session_id,
            ) {
                return;
            }
            if let Some(member) = group.participants.get_mut(&session_id) {
                if is_stale_client_update(member.last_client_when, when) {
                    debug!(
                        group_id = %group.group_id,
                        session_id = %session_id,
                        "Ignoring stale SyncPlay ready update"
                    );
                    return;
                }
                member.last_client_when = Some(when);
                member.is_buffering = false;
            }
            debug!(
                group_id = %group.group_id,
                playlist_item_id = ?payload.playlist_item_id,
                position_ticks = payload.position_ticks,
                "SyncPlay ready update"
            );
            let client_position = client_position_ticks(payload.position_ticks);
            if group.pending_position_ticks.is_none() && group.state != GroupStateType::Waiting {
                if when > group.last_updated_at {
                    group.last_updated_at = when;
                }
                group.touch();
                return;
            }
            group.state = GroupStateType::Waiting;
            if group.pending_position_ticks.is_none() {
                group.pending_position_ticks = Some(client_position);
            }
            if when > group.last_updated_at {
                group.last_updated_at = when;
            }
            group.touch();
            sync_state.resolve_waiting(group, "Ready");
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn set_ignore_wait(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<IgnoreWaitRequestDto>,
) -> Result<StatusCode, StatusCode> {
    let session_id = session.session_id.clone();
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            if let Some(member) = group.participants.get_mut(&session_id) {
                member.ignore_wait = payload.ignore_wait;
            }
            group.touch();
            sync_state.resolve_waiting(group, "IgnoreWait");
        })
        .await;

    Ok(StatusCode::NO_CONTENT)
}

fn navigate_playlist(
    group: &mut SyncPlayGroup,
    sync_state: &mut super::service::SyncPlayState,
    playlist_item_id: Option<Uuid>,
    direction: isize,
    queue_reason: PlayQueueUpdateReason,
    state_reason: &'static str,
    log_label: &'static str,
) {
    if group.playlist.is_empty() {
        return;
    }
    let len = group.playlist.len();
    let current = playlist_item_id
        .and_then(|id| {
            group
                .playlist
                .iter()
                .position(|item| item.playlist_item_id == id)
        })
        .or(group.playing_item_index)
        .unwrap_or(0);
    let target = ((current as isize + direction).rem_euclid(len as isize)) as usize;
    info!(
        group_id = %group.group_id,
        from_index = current,
        to_index = target,
        log_label,
    );
    group.playing_item_index = Some(target);
    group.set_position(0, Utc::now());
    group.pending_position_ticks = Some(0);
    group.transition_to_waiting(group.is_playing);
    group.touch_queue();
    sync_state.broadcast_queue_update(group, queue_reason);
    sync_state.broadcast_state_update(group, state_reason);
}

pub async fn next_item(
    State(state): State<AppState>,
    session: SessionContext,
    payload: Option<Json<NextItemRequestDto>>,
) -> Result<StatusCode, StatusCode> {
    let playlist_item_id = payload.as_ref().and_then(|p| p.0.playlist_item_id);
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            navigate_playlist(
                group,
                sync_state,
                playlist_item_id,
                1,
                PlayQueueUpdateReason::NextItem,
                "NextItem",
                "SyncPlay next item",
            );
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn previous_item(
    State(state): State<AppState>,
    session: SessionContext,
    payload: Option<Json<NextItemRequestDto>>,
) -> Result<StatusCode, StatusCode> {
    let playlist_item_id = payload.as_ref().and_then(|p| p.0.playlist_item_id);
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            navigate_playlist(
                group,
                sync_state,
                playlist_item_id,
                -1,
                PlayQueueUpdateReason::PreviousItem,
                "PreviousItem",
                "SyncPlay previous item",
            );
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn set_repeat_mode(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<SetRepeatModeRequestDto>,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            group.repeat_mode = payload.mode;
            group.touch_queue();
            sync_state.broadcast_queue_update(group, PlayQueueUpdateReason::RepeatMode);
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn set_shuffle_mode(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<SetShuffleModeRequestDto>,
) -> Result<StatusCode, StatusCode> {
    state
        .syncplay
        .with_group_for_session(&session, move |group, sync_state| {
            group.shuffle_mode = payload.mode;
            group.touch_queue();
            sync_state.broadcast_queue_update(group, PlayQueueUpdateReason::ShuffleMode);
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn ping(
    State(state): State<AppState>,
    session: SessionContext,
    Json(payload): Json<PingRequestDto>,
) -> Result<StatusCode, StatusCode> {
    let session_id = session.session_id.clone();
    state
        .syncplay
        .with_group_for_session(&session, move |group, _| {
            if let Some(member) = group.participants.get_mut(&session_id) {
                member.ping = payload.ping.max(0.0).round() as u64;
            }
            group.touch();
        })
        .await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_utc_time(
    Query(_query): Query<HashMap<String, String>>,
) -> Result<Json<UtcTimeResponse>, StatusCode> {
    let request_reception_time = Utc::now();
    let response_transmission_time = Utc::now();
    debug!("Handled local /GetUtcTime request");
    Ok(Json(UtcTimeResponse {
        request_reception_time,
        response_transmission_time,
    }))
}

#[cfg(test)]
mod playlist_correction_tests {
    use super::*;
    use crate::encryption::HashedPassword;
    use crate::handlers::syncplay::service::SyncPlayService;
    use crate::user_authorization_service::{LocalCredential, User};
    use tokio::sync::mpsc;

    fn session(id: &str) -> SessionContext {
        SessionContext {
            session_id: format!("{id}:web"),
            user: User {
                id: id.into(),
                virtual_key: format!("vk-{id}"),
                original_username: id.to_string(),
                local_credential: LocalCredential::Password(HashedPassword::from_hashed(
                    "0".repeat(64),
                )),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        }
    }

    /// Run one readiness report carrying `reported`, and say whether the proxy
    /// answered it with a queue correction instead of recording it.
    async fn correction_sent(
        service: &SyncPlayService,
        caller: &SessionContext,
        reported: Uuid,
    ) -> bool {
        let out = std::cell::Cell::new(false);
        let _ = service
            .with_group_for_session(caller, |group, sync_state| {
                out.set(try_send_playlist_correction(
                    group,
                    sync_state,
                    Some(reported),
                    &caller.session_id,
                ));
            })
            .await;
        out.get()
    }

    #[tokio::test]
    async fn a_stale_client_is_corrected_once_not_on_every_report() {
        let service = SyncPlayService::new();
        let caller = session("u1");
        let (tx, _rx) = mpsc::channel::<String>(64);
        service
            .register_websocket(caller.session_id.clone(), tx)
            .await;
        service
            .create_group(&caller, "party".to_string())
            .await
            .expect("group creation should succeed");

        let _ = service
            .with_group_for_session(&caller, |group, _| {
                group.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                group.playing_item_index = Some(0);
            })
            .await;

        // The client keeps reporting the item it was playing a moment ago,
        // which is what a client does while it is being restarted.
        let stale = Uuid::new_v4();
        let answers = [
            correction_sent(&service, &caller, stale).await,
            correction_sent(&service, &caller, stale).await,
            correction_sent(&service, &caller, stale).await,
            correction_sent(&service, &caller, stale).await,
        ];

        assert_eq!(
            answers,
            [true, false, false, false],
            "a stale client must be corrected once and then have its reports \
             recorded; correcting every report restarts its playback about once \
             a second forever and never lets the group leave Waiting"
        );
    }

    #[tokio::test]
    async fn a_new_mismatch_is_still_corrected_after_the_queue_moves_on() {
        let service = SyncPlayService::new();
        let caller = session("u1");
        let (tx, _rx) = mpsc::channel::<String>(64);
        service
            .register_websocket(caller.session_id.clone(), tx)
            .await;
        service
            .create_group(&caller, "party".to_string())
            .await
            .expect("group creation should succeed");

        let _ = service
            .with_group_for_session(&caller, |group, _| {
                group.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                group.playing_item_index = Some(0);
            })
            .await;

        let stale = Uuid::new_v4();
        assert!(correction_sent(&service, &caller, stale).await);
        assert!(!correction_sent(&service, &caller, stale).await);

        // The group moves to a new item, so the client is owed a fresh
        // correction rather than being written off by the earlier one.
        let _ = service
            .with_group_for_session(&caller, |group, _| {
                group.transition_to_waiting(true);
            })
            .await;

        assert!(
            correction_sent(&service, &caller, stale).await,
            "a correction must be allowed again once the group's item changes"
        );
    }
}
