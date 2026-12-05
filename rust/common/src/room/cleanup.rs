use std::panic::{AssertUnwindSafe, catch_unwind};

use super::{
    CommonEvent, Delivery, Dispatch, OutboundPayload, RoomCleanupToken, RoomService, SessionId,
    Value, WsCode, WsNameEvent, shutdown::stop_game_state,
};

impl RoomService {
    /// 正常断线保留重连宽限期；回调失败的状态不得继续接收请求或重连。
    pub(crate) fn disconnect_with_cleanup_grace(
        &mut self,
        session_id: SessionId,
    ) -> (Dispatch, Option<RoomCleanupToken>) {
        let mut dispatch = Dispatch::default();
        let Some(mut session) = self.sessions.remove(&session_id) else {
            return (dispatch, None);
        };
        let disconnected_at = tokio::time::Instant::now();
        let room_key = session.room_key.clone();
        let cleanup = catch_unwind(AssertUnwindSafe(|| {
            self.mark_disconnected(session_id, &mut session, &mut dispatch);
            room_key
                .as_deref()
                .and_then(|key| self.begin_abandoned_room_cleanup(key, disconnected_at))
        }));
        match cleanup {
            Ok(cleanup) => (dispatch, cleanup),
            Err(_) => {
                tracing::error!(
                    session_id,
                    ?room_key,
                    "game callback panicked during disconnect; retiring room"
                );
                // 丢弃尚未发送的部分状态事件。已移除会话后不能再依赖游戏回调登记清理。
                let dispatch = room_key
                    .as_deref()
                    .and_then(|key| self.retire_room(key, true, None))
                    .unwrap_or_default();
                (dispatch, None)
            }
        }
    }

    /// 清理断线房间；游戏状态异常也不能跳过会话解绑和在线成员的解散通知。
    pub(crate) fn cleanup_abandoned_room_with_dispatch(
        &mut self,
        cleanup: RoomCleanupToken,
    ) -> Option<Dispatch> {
        let token_matches = self
            .rooms
            .get(&cleanup.room_key)
            .is_some_and(|entry| entry.pending_cleanup_generation == Some(cleanup.generation));
        if !token_matches {
            return None;
        }
        if !cleanup.force && !self.connected_session_ids(&cleanup.room_key).is_empty() {
            if let Some(entry) = self.rooms.get_mut(&cleanup.room_key) {
                entry.pending_cleanup_generation = None;
                if let Some(task) = entry.cleanup_task.take() {
                    task.abort();
                }
            }
            return None;
        }
        self.retire_room(&cleanup.room_key, cleanup.force, None)
    }

    /// 只由生命周期终止路径调用；会话登记独立于游戏状态，因此回调异常也可以解绑。
    pub(crate) fn retire_room(
        &mut self,
        room_key: &str,
        notify_connected: bool,
        actor: Option<(SessionId, String)>,
    ) -> Option<Dispatch> {
        let connected = self.connected_session_ids(room_key);
        let mut entry = self.rooms.remove(room_key)?;
        if let Some(handle) = &entry.official_match {
            handle.finish();
        }
        // 房主可能早已断线，名称尽力读取；会话清理不依赖游戏维护的 roster。
        let owner_name = actor
            .as_ref()
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| {
                catch_unwind(AssertUnwindSafe(|| {
                    entry
                        .state
                        .players()
                        .get(&0)
                        .map(|(_, name)| name.clone())
                        .unwrap_or_default()
                }))
                .unwrap_or_else(|_| {
                    tracing::error!(room_key, "failed to read owner name during room cleanup");
                    String::new()
                })
            });
        stop_game_state(entry.state.as_mut(), room_key, true);
        let event = CommonEvent {
            code: WsCode::DISBAND as i32,
            data: serde_json::to_value(WsNameEvent { name: owner_name }).unwrap_or(Value::Null),
        };
        let mut dispatch = Dispatch::default();
        for (session_id, session) in &mut self.sessions {
            if session.room_key.as_deref() != Some(room_key) {
                continue;
            }
            session.room_key = None;
            session.position = None;
            session.official_session_id = None;
            session.official_user_id = None;
            if notify_connected
                && connected.contains(session_id)
                && actor.as_ref().is_none_or(|(id, _)| id != session_id)
            {
                dispatch.messages.push(Delivery {
                    recipient: *session_id,
                    payload: OutboundPayload::Event(event.clone()),
                });
            }
        }
        Some(dispatch)
    }
}
