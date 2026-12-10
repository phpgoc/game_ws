use std::{
    collections::HashSet,
    panic::{AssertUnwindSafe, catch_unwind},
};

use super::{
    AI_SESSION_ID_BASE, Dispatch, RoomService, SessionId, callback::discard_callback_panic,
};

pub(super) struct AiSessionAllocation {
    used: HashSet<SessionId>,
    failed_rooms: Vec<String>,
}

impl RoomService {
    /// 每批只读取一次房间名单，不让另一个房间的回调失败冒充目标房间失败。
    pub(super) fn prepare_ai_session_allocation(&self, target: &str) -> AiSessionAllocation {
        let mut allocation = AiSessionAllocation {
            used: self.sessions.keys().copied().collect(),
            failed_rooms: Vec::new(),
        };
        for (key, entry) in &self.rooms {
            match catch_unwind(AssertUnwindSafe(|| entry.state.players())) {
                Ok(players) => allocation.used.extend(players.values().map(|(id, _)| *id)),
                Err(panic) if key == target => std::panic::resume_unwind(panic),
                Err(panic) => {
                    discard_callback_panic(panic);
                    allocation.failed_rooms.push(key.clone());
                }
            }
        }
        allocation.failed_rooms.sort();
        allocation
    }

    pub(super) fn allocate_ai_session_id(
        &mut self,
        allocation: &mut AiSessionAllocation,
    ) -> Option<SessionId> {
        loop {
            let sequence = self.next_ai_sequence.checked_add(1)?;
            let candidate = AI_SESSION_ID_BASE.checked_add(sequence)?;
            self.next_ai_sequence = sequence;
            if allocation.used.insert(candidate) {
                return Some(candidate);
            }
        }
    }

    /// 目标变更已成功，异常房间的解散与成功事件一起返回给运行时提交。
    pub(super) fn finish_ai_session_allocation(
        &mut self,
        allocation: AiSessionAllocation,
        dispatch: &mut Dispatch,
    ) {
        for key in allocation.failed_rooms {
            tracing::error!(room_key = %key, "roster callback failed during AI allocation; retiring room");
            if let Some(retired) = self.retire_room(&key, true, None) {
                dispatch.messages.extend(retired.messages);
            }
        }
    }
}
