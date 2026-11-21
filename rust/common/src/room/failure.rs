use std::sync::Arc;

use super::{Dispatch, RoomService, SessionId};

#[cfg(test)]
mod tests;

pub(crate) struct GameRequestFailureToken {
    room_key: String,
    identity: Arc<()>,
}

impl RoomService {
    /// 在游戏处理器运行前记录房间身份，不依赖可能失败的游戏状态回调。
    pub(crate) fn game_request_failure_token(
        &self,
        session_id: SessionId,
    ) -> Option<GameRequestFailureToken> {
        let room_key = self.room_key_of(session_id)?;
        let entry = self.rooms.get(&room_key)?;
        Some(GameRequestFailureToken {
            room_key,
            identity: entry.identity.clone(),
        })
    }

    pub(crate) fn retire_failed_game_request(
        &mut self,
        token: GameRequestFailureToken,
        session_id: SessionId,
    ) -> Option<Dispatch> {
        let entry = self.rooms.get(&token.room_key)?;
        // 处理器可能已经结束旧房间并创建同名房间，旧请求不得终止新实例。
        if !Arc::ptr_eq(&entry.identity, &token.identity) {
            return None;
        }
        tracing::error!(session_id, room_key = %token.room_key, "game request panicked; retiring room");
        let mut dispatch = self.retire_room(&token.room_key, true, None)?;
        dispatch
            .messages
            .retain(|message| message.recipient != session_id);
        Some(dispatch)
    }
}
