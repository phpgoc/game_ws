use std::future::Future;

use anyhow::Context;
use tokio::{sync::watch, task::JoinHandle};

use super::{GameHandler, GameRegistry, RuntimeStopHandle, SessionSenders, StopSignal, deliver};
use crate::room::GameRequestFailureToken;
use crate::{ClientRequest, Dispatch, OfficialStartIdentity};
use crate::{RoomService, SessionId};

pub(super) struct GameRequestFailure {
    token: Option<GameRequestFailureToken>,
    panic: Box<dyn std::any::Any + Send>,
}

impl GameRequestFailure {
    pub(super) fn new(
        token: Option<GameRequestFailureToken>,
        panic: Box<dyn std::any::Any + Send>,
    ) -> Self {
        Self { token, panic }
    }

    pub(super) async fn retire(
        self,
        room: &mut RoomService,
        senders: &SessionSenders,
        session_id: SessionId,
    ) -> ! {
        if let Some(token) = self.token
            && let Some(dispatch) = room.retire_failed_game_request(token, session_id)
            && let Err(error) = deliver(dispatch, senders).await
        {
            tracing::warn!(
                session_id,
                ?error,
                "failed to deliver game request retirement"
            );
        }
        std::panic::resume_unwind(self.panic)
    }
}

/// 分派前的暂停/会员检查与游戏请求共用故障边界，不能留下已部分修改的状态。
pub(super) fn handle_game_request(
    room: &mut RoomService,
    handler: &mut dyn GameHandler,
    session_id: SessionId,
    request: ClientRequest,
    refresh_start_membership: Option<&Option<(OfficialStartIdentity, super::JoinAuthorization)>>,
) -> Result<Dispatch, GameRequestFailure> {
    let token = room.game_request_failure_token(session_id);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut updates = Dispatch::default();
        if let Some(refresh_result) = refresh_start_membership {
            let Some((identity, authorization)) =
                refresh_result.as_ref().filter(|(identity, authorization)| {
                    authorization.user_id == Some(identity.user_id)
                        && room.official_start_identity(session_id).as_ref() == Some(identity)
                })
            else {
                return room.error_response(
                    session_id,
                    request.route,
                    share_type_public::WsResponseCode::NO_PERMISSION,
                );
            };
            if room.is_room_paused(&identity.room_key) {
                return room.error_response(
                    session_id,
                    request.route,
                    share_type_public::WsResponseCode::NO_PERMISSION,
                );
            }
            // 建房开关只放宽房主的开局权限，不能作为 AI 托管的会员凭证。
            if !room.refresh_session_membership(
                session_id,
                authorization.has_active_membership,
                &mut updates,
            ) || !authorization.can_create_room
            {
                let denied = room.error_response(
                    session_id,
                    request.route,
                    share_type_public::WsResponseCode::NO_PERMISSION,
                );
                updates.messages.extend(denied.messages);
                return updates;
            }
        } else if room
            .room_key_of(session_id)
            .is_some_and(|key| room.is_room_paused(&key))
            && !handler.allows_game_request_while_paused(request.route)
        {
            return room.error_response(
                session_id,
                request.route,
                share_type_public::WsResponseCode::NO_PERMISSION,
            );
        }
        let dispatch = handler.handle_game_request(room, session_id, request);
        if updates.messages.is_empty() {
            return dispatch;
        }
        updates.messages.extend(dispatch.messages);
        updates
    }))
    .map_err(|panic| GameRequestFailure::new(token, panic))
}

/// JOIN 的游戏回调可能在会话绑定前修改名单，不能只靠会话反查异常房间。
/// 调用方仍持有房间服务锁，移除目标房间并先把解散消息入队，再沿 panic 出口清理连接。
pub(super) async fn retire_failed_join(
    room: &mut RoomService,
    senders: &SessionSenders,
    session_id: SessionId,
    join: &share_type_public::WsJoinRequest,
) {
    if room.room_game_id(&join.password) != Some(join.game_id)
        || room
            .room_key_of(session_id)
            .is_some_and(|key| key != join.password)
    {
        return;
    }
    tracing::error!(session_id, room_key = %join.password, "game callback panicked during JOIN; retiring room");
    if let Some(mut dispatch) = room.retire_room(&join.password, true, None) {
        dispatch
            .messages
            .retain(|message| message.recipient != session_id);
        if let Err(error) = deliver(dispatch, senders).await {
            tracing::warn!(
                session_id,
                ?error,
                "failed to deliver partially joined room retirement"
            );
        }
    }
}

pub(super) async fn close_games(registry: &GameRegistry) -> anyhow::Result<()> {
    let mut official_tasks = Vec::with_capacity(registry.slots.len());
    let mut failed_room_count = 0_usize;
    let mut claims = Vec::new();
    for slot in &registry.slots {
        let mut room = slot.room_service.lock().await;
        claims.extend(room.drain_claims());
        let (tasks, room_failures) = room.close_runtime_tasks();
        official_tasks.push(tasks);
        failed_room_count = failed_room_count.saturating_add(room_failures);
    }
    for claim in claims {
        if let Ok(mut reservation) = std::sync::Arc::try_unwrap(claim) {
            reservation.release().await;
        }
    }
    let failed_tasks = futures_util::future::join_all(
        official_tasks
            .into_iter()
            .map(crate::official::drain_official_tasks),
    )
    .await
    .into_iter()
    .fold(0_usize, usize::saturating_add);

    let mut failures = Vec::new();
    if failed_room_count != 0 {
        failures.push(format!(
            "game stop callback panicked in {failed_room_count} room(s)"
        ));
    }
    if failed_tasks != 0 {
        failures.push(format!("{failed_tasks} official background task(s) failed"));
    }
    registry.user_room_claim_tasks.drain().await;
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
    Ok(())
}

/// 仅用于尚未修改业务状态的等待；已提交状态的消息必须继续按顺序入队。
pub(super) async fn while_connected<T>(
    work: impl Future<Output = T>,
    stop: &mut StopSignal,
    disconnect: &mut watch::Receiver<bool>,
) -> Option<T> {
    if *disconnect.borrow() {
        return None;
    }
    tokio::select! {
        biased;
        _ = stop.stopped() => None,
        _ = disconnect.changed() => None,
        result = work => {
            // 工作 Future 也可能在本次 poll 中触发断线或停服；select 不会
            // 重新轮询先前检查过的取消分支，不能把已取得的锁交给业务提交。
            if *disconnect.borrow()
                || disconnect.has_changed().is_err()
                || stop.is_stopped()
                || stop.rx.has_changed().is_err()
            {
                None
            } else {
                Some(result)
            }
        },
    }
}

struct OwnedRuntime<T> {
    stop: RuntimeStopHandle,
    task: JoinHandle<anyhow::Result<T>>,
}

impl<T> Drop for OwnedRuntime<T> {
    fn drop(&mut self) {
        // 宿主 Future 被取消时也走正常停止路径。任务保留所有权，完成连接清理及
        // 官方任务排空；不能 abort，否则会跳过需要 await 的会话与结算清理。
        self.stop.stop();
    }
}

pub(super) async fn run_owned_runtime<T: Send + 'static>(
    runtime: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    stop: RuntimeStopHandle,
    mut external_stop: StopSignal,
) -> anyhow::Result<T> {
    let mut owned = OwnedRuntime {
        stop,
        task: tokio::spawn(runtime),
    };
    let result = tokio::select! {
        biased;
        _ = external_stop.stopped() => {
            owned.stop.stop();
            (&mut owned.task).await
        }
        result = &mut owned.task => result,
    };
    result.context("websocket runtime task failed")?
}
