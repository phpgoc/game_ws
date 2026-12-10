use std::panic::{AssertUnwindSafe, catch_unwind};

use super::RoomService;

/// 回调和 panic 载荷的析构分别隔离，避免错误处理本身中断其他房间的停服。
fn stop_callback_succeeded(callback: impl FnOnce()) -> bool {
    let Err(payload) = catch_unwind(AssertUnwindSafe(callback)) else {
        return true;
    };
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        // 二次异常的载荷也可能在析构时继续 panic。仅保留这一异常对象，
        // 不递归析构不可信载荷；普通 panic 载荷仍正常释放。
        std::mem::forget(secondary);
    }
    false
}

/// 只在房间生命周期结束时使用；异常状态只能终止，不能恢复为可继续游戏的状态。
pub(super) fn stop_game_state(state: &mut dyn crate::GameState, clear_countdown: bool) -> bool {
    let countdown_failed =
        clear_countdown && !stop_callback_succeeded(|| state.set_turn_countdown(0));
    let stop_failed = !stop_callback_succeeded(|| state.request_stop());
    if !countdown_failed && !stop_failed {
        return true;
    }
    tracing::error!(countdown_failed, stop_failed, "game stop callback panicked");
    // 不清除 poison。公共状态获取也可能是异常游戏回调，后备路径必须独立隔离。
    if !stop_callback_succeeded(|| {
        let common = state.shared_common_state();
        let mut common = common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        common.turn_countdown = 0;
        common.request_stop();
    }) {
        tracing::error!("failed to set common game stop flag");
    }
    false
}

impl RoomService {
    /// 停止全部房间并封闭任务登记；逐房隔离回调异常，调用方仍须锁外排空任务。
    pub(crate) fn close_runtime_tasks(&mut self) -> (crate::official::OfficialTaskDrain, usize) {
        let mut failed_room_count = 0_usize;
        for entry in self.rooms.values_mut() {
            // 生命周期资源不依赖游戏回调，必须先取消计时器并通知官方结束任务。
            if let Some(cleanup) = entry.cleanup_task.take() {
                cleanup.abort();
            }
            if let Some(handle) = &entry.official_match {
                handle.finish();
            }
            if !stop_game_state(entry.state.as_mut(), false) {
                failed_room_count = failed_room_count.saturating_add(1);
            }
        }
        (self.official_tasks.close(), failed_room_count)
    }
}

#[cfg(test)]
mod tests;
