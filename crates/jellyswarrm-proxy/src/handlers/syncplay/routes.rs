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
    crate::sessions::release_misfiled_sockets(state, session).await;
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
    crate::sessions::release_misfiled_sockets(&state, &session).await;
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
            // Someone may resume a group that is playing already.
            group.freeze_at_estimated_position(Utc::now());
            if group.state != GroupStateType::Playing {
                group.expect_members_to_start();
            }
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
            let client_position = SyncPlayGroup::reported_position_ticks(
                payload.position_ticks,
                group.estimated_position_ticks(when),
            );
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
            let client_position = SyncPlayGroup::reported_position_ticks(
                payload.position_ticks,
                group.estimated_position_ticks(when),
            );
            if group.pending_position_ticks.is_none() && group.state != GroupStateType::Waiting {
                if when > group.last_updated_at {
                    group.last_updated_at = when;
                }
                group.touch();
                if group.state == GroupStateType::Playing && payload.is_playing {
                    sync_state.member_started(group, &session_id, payload.position_ticks, when);
                }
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
mod late_start_tests {
    //! Jellyfin Media Player reports ready before it has loaded anything, so
    //! the group starts without it. What it sends is taken from its log.
    use super::*;
    use crate::sessions::tests::Fixture;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    const START: i64 = 16_162_390_000;

    struct Party {
        f: Fixture,
        item: Uuid,
        members: Vec<(SessionContext, mpsc::Receiver<String>)>,
    }

    impl Party {
        /// A group that began playing at `START` some time ago, as far as the
        /// server is concerned.
        async fn started(size: usize, seconds_ago: i64) -> Self {
            let f = Fixture::new().await;
            let mut members = Vec::new();
            for i in 0..size {
                let session = f.session(&format!("device-{i}")).await;
                let (tx, rx) = mpsc::channel::<String>(64);
                f.state
                    .syncplay
                    .register_websocket(session.session_id.clone(), tx)
                    .await;
                members.push((session, rx));
            }
            let service = &f.state.syncplay;
            let host = members[0].0.clone();
            let group = service.create_group(&host, "party".into()).await.unwrap();
            for (session, _) in &members[1..] {
                assert!(service.join_group(session, group.group_id, None).await);
            }
            let item = Uuid::new_v4();
            let _ = service
                .with_group_for_session(&host, |group, _| {
                    group.playlist = vec![SyncPlayQueueItem {
                        item_id: "media".into(),
                        playlist_item_id: item,
                    }];
                    group.playing_item_index = Some(0);
                    group.set_position(START, Utc::now());
                    group.pending_position_ticks = Some(START);
                    group.transition_to_waiting(true);
                })
                .await;
            let mut party = Self { f, item, members };
            // Both the real first report and JMP's premature one start the group.
            for i in 0..size {
                party.report(i, 0, false).await;
            }
            party.rewind_clock(seconds_ago).await;
            party.commands(0);
            for i in 0..size {
                party.commands(i);
            }
            party
        }

        /// Let `seconds` pass for the group without waiting for them.
        async fn rewind_clock(&self, seconds: i64) {
            let _ = self
                .f
                .state
                .syncplay
                .with_group_for_session(&self.members[0].0, |group, _| {
                    assert_eq!(group.state, GroupStateType::Playing);
                    group.position_base_when = Utc::now() - Duration::seconds(seconds);
                })
                .await;
        }

        async fn report(&self, member: usize, position_ticks: i64, is_playing: bool) {
            let body = serde_json::from_value(json!({
                "When": Utc::now(), "PositionTicks": position_ticks,
                "IsPlaying": is_playing, "PlaylistItemId": self.item,
            }))
            .unwrap();
            ready(
                State(self.f.state.clone()),
                self.members[member].0.clone(),
                Json(body),
            )
            .await
            .unwrap();
        }

        /// The playback commands a member has been sent since last asked.
        fn commands(&mut self, member: usize) -> Vec<Value> {
            let mut commands = Vec::new();
            while let Ok(text) = self.members[member].1.try_recv() {
                let message: Value = serde_json::from_str(&text).unwrap();
                if message["MessageType"] == "SyncPlayCommand" {
                    commands.push(message["Data"].clone());
                }
            }
            commands
        }

        async fn group_seconds(&self) -> f64 {
            let group = self
                .f
                .state
                .syncplay
                .get_group_snapshot_for_session(&self.members[0].0.session_id)
                .await
                .unwrap();
            group.estimated_position_ticks(Utc::now()) as f64 / 1e7
        }
    }

    fn names(commands: &[Value]) -> Vec<&str> {
        commands
            .iter()
            .map(|c| c["Command"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn the_group_clock_waits_for_the_first_member_that_really_starts() {
        let mut party = Party::started(2, 7).await;
        // 1616 s, which JMP reports in seconds where milliseconds are meant.
        party.report(0, 16_160_000, true).await;
        let now = party.group_seconds().await;
        assert!((1615.5..1618.0).contains(&now), "group is at {now}");
        // Nobody is interrupted: a lone Unpause leaves a playing client alone.
        assert_eq!(names(&party.commands(0)), ["Unpause"]);
        assert_eq!(names(&party.commands(1)), ["Unpause"]);
        // The second one starts moments later and is close enough.
        party.report(1, 16_162_390_000, true).await;
        assert!(party.commands(0).is_empty() && party.commands(1).is_empty());
    }

    #[tokio::test]
    async fn a_member_starting_after_the_others_is_moved_to_the_group() {
        for (late_position, unit) in [(16_160_000, "seconds"), (START, "milliseconds")] {
            let mut party = Party::started(2, 0).await;
            party.report(0, START, true).await;
            party.rewind_clock(7).await;
            assert!(party.commands(0).is_empty());

            party.report(1, late_position, true).await;
            assert!(party.commands(0).is_empty(), "the others keep playing");
            let commands = party.commands(1);
            assert_eq!(names(&commands), ["Pause", "Unpause"], "{unit}");
            let when = |c: &Value| -> chrono::DateTime<Utc> {
                serde_json::from_value(c["When"].clone()).unwrap()
            };
            assert!(when(&commands[0]) < Utc::now(), "pauses at once");
            let resumes_in = (when(&commands[1]) - Utc::now()).num_milliseconds();
            assert!((500..=2000).contains(&resumes_in), "{resumes_in}");
            // It resumes where the group will be by then.
            let target = commands[1]["PositionTicks"].as_i64().unwrap() as f64 / 1e7;
            assert_eq!(commands[0]["PositionTicks"], commands[1]["PositionTicks"]);
            let expected = party.group_seconds().await + resumes_in as f64 / 1000.0;
            assert!((target - expected).abs() < 0.2, "{target} vs {expected}");
        }
    }

    #[tokio::test]
    async fn a_member_that_stays_late_is_not_restarted_forever() {
        let mut party = Party::started(2, 0).await;
        party.report(0, START, true).await;
        party.rewind_clock(7).await;
        let mut moved = 0;
        for _ in 0..6 {
            party.report(1, 16_160_000, true).await;
            moved += usize::from(!party.commands(1).is_empty());
        }
        assert_eq!(moved, 2);
    }

    #[tokio::test]
    async fn reports_that_show_no_real_lag_change_nothing() {
        let mut party = Party::started(2, 0).await;
        party.report(0, START, true).await;
        party.rewind_clock(7).await;
        // In step, paused, or still not loaded.
        for (position, is_playing) in [
            (START + 70_000_000, true),
            (16_230_000, true),
            (16_160_000, false),
            (0, true),
        ] {
            party.report(1, position, is_playing).await;
            assert!(party.commands(1).is_empty(), "{position} {is_playing}");
        }
        let now = party.group_seconds().await;
        assert!((1622.5..1625.0).contains(&now), "group is at {now}");
    }

    #[tokio::test]
    async fn buffering_while_paused_does_not_send_the_group_to_the_beginning() {
        let party = Party::started(1, 0).await;
        let host = party.members[0].0.clone();
        let app = || State(party.f.state.clone());
        pause(app(), host.clone()).await.unwrap();
        let body = serde_json::from_value(json!({
            "When": Utc::now(), "PositionTicks": 16_160_000,
            "IsPlaying": false, "PlaylistItemId": party.item,
        }))
        .unwrap();
        buffering(app(), host, Json(body)).await.unwrap();
        party.report(0, 16_160_000, false).await;
        let now = party.group_seconds().await;
        assert!((1615.5..1618.0).contains(&now), "group is at {now}");
    }

    #[tokio::test]
    async fn resuming_a_playing_group_does_not_rewind_it() {
        let party = Party::started(1, 60).await;
        unpause(State(party.f.state.clone()), party.members[0].0.clone())
            .await
            .unwrap();
        let now = party.group_seconds().await;
        assert!((1676.0..1678.0).contains(&now), "group is at {now}");
    }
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
