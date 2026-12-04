use std::panic::{AssertUnwindSafe, catch_unwind};

use super::RoomService;

/// 只在房间生命周期结束时使用；异常状态只能终止，不能恢复为可继续游戏的状态。
pub(super) fn stop_game_state(
    state: &mut dyn crate::GameState,
    room_key: &str,
    clear_countdown: bool,
) -> bool {
    let countdown_failed =
        clear_countdown && catch_unwind(AssertUnwindSafe(|| state.set_turn_countdown(0))).is_err();
    let stop_failed = catch_unwind(AssertUnwindSafe(|| state.request_stop())).is_err();
    if !countdown_failed && !stop_failed {
        return true;
    }
    tracing::error!(
        room_key,
        countdown_failed,
        stop_failed,
        "game stop callback panicked"
    );
    // 不清除 poison。公共状态获取也可能是异常游戏回调，后备路径必须独立隔离。
    if catch_unwind(AssertUnwindSafe(|| {
        let common = state.shared_common_state();
        let mut common = common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        common.turn_countdown = 0;
        common.request_stop();
    }))
    .is_err()
    {
        tracing::error!(room_key, "failed to set common game stop flag");
    }
    false
}

impl RoomService {
    /// 停止全部房间并封闭任务登记；逐房隔离回调异常，调用方仍须锁外排空任务。
    pub(crate) fn close_runtime_tasks(
        &mut self,
    ) -> (crate::official::OfficialTaskDrain, Vec<String>) {
        let mut failed_rooms = Vec::new();
        for (room_key, entry) in &mut self.rooms {
            // 生命周期资源不依赖游戏回调，必须先取消计时器并通知官方结束任务。
            if let Some(cleanup) = entry.cleanup_task.take() {
                cleanup.abort();
            }
            if let Some(handle) = &entry.official_match {
                handle.finish();
            }
            if !stop_game_state(entry.state.as_mut(), room_key, false) {
                failed_rooms.push(room_key.clone());
            }
        }
        failed_rooms.sort();
        (self.official_tasks.close(), failed_rooms)
    }
}

#[cfg(test)]
mod tests;
