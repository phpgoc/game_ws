use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Weak},
};

use futures_util::FutureExt;
use tokio::sync::Mutex;

use super::RoomService;
use crate::{SessionSenders, official::OfficialTasks};

/// 仅授权当前游戏实例的后台循环；清桌、换局或重建同名房间后即失效。
pub struct GameLoopGuard {
    key: String,
    identity: Weak<()>,
    tasks: OfficialTasks,
}

impl RoomService {
    pub fn game_loop_guard(&self, room_key: &str) -> Option<GameLoopGuard> {
        let entry = self.rooms.get(room_key)?;
        Some(GameLoopGuard {
            key: room_key.to_owned(),
            identity: Arc::downgrade(&entry.game_loop_identity),
            tasks: self.official_tasks.clone(),
        })
    }
}

impl GameLoopGuard {
    /// 停服会等待已接受循环；panic 后终止受损房间，不恢复其中毒状态。
    pub fn spawn(
        self,
        service: Arc<Mutex<RoomService>>,
        senders: SessionSenders,
        game_loop: impl Future<Output = ()> + Send + 'static,
    ) -> bool {
        // 只有房间当前实例持有身份的强引用；旧守卫不能为新局登记任务。
        // 开始执行后的循环仍由自身的状态校验退出，以保留其清理和异常报告。
        if self.identity.strong_count() == 0 {
            tracing::debug!(room_key = %self.key, "stale game loop rejected");
            return false;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!(room_key = %self.key, "game loop requires a Tokio runtime");
            return false;
        };
        let Self {
            key,
            identity,
            tasks,
        } = self;
        tasks.spawn(&runtime, async move {
            // 登记与首次调度之间也可能已经换局。尚未执行的旧循环直接释放
            // 捕获资源，不能先读取旧锁再把旧状态异常计入当前运行时停服结果。
            if identity.strong_count() == 0 {
                tracing::debug!(room_key = %key, "unpolled stale game loop skipped");
                return Ok(());
            }
            if let Err(panic) = AssertUnwindSafe(game_loop).catch_unwind().await {
                let reason = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic")
                    .to_owned();
                drop(panic);
                let mut room = service.lock().await;
                let current = room.rooms.get(&key).is_some_and(|entry| {
                    identity.ptr_eq(&Arc::downgrade(&entry.game_loop_identity))
                });
                if current && let Some(dispatch) = room.retire_room(&key, true, None) {
                    let senders = senders.lock().await;
                    for delivery in dispatch.messages {
                        if let Some(sender) = senders.get(&delivery.recipient)
                            && let Ok(frame) = crate::to_text_message(&delivery.payload)
                        {
                            let _ = sender.send(frame);
                        }
                    }
                }
                return Err(anyhow::anyhow!(
                    "game loop panicked for room {}: {reason}",
                    key
                ));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
