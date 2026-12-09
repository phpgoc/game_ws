use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, Weak},
};

/// 尚未开始的游戏循环所拥有的状态索引登记。
///
/// 在索引锁释放后创建，再用 `run` 包裹传给 `GameLoopGuard::spawn` 的 Future。
/// 任务开始前被拒绝、跳过或丢弃时，只移除仍指向自身的索引，不读取旧牌局锁。
/// 任务开始后由游戏原有逻辑管理索引，以保留终局快照等行为。
#[must_use]
pub struct GameLoopRegistration<T> {
    key: String,
    expected: Option<Weak<T>>,
    registry: Arc<Mutex<HashMap<String, Arc<T>>>>,
}

impl<T> GameLoopRegistration<T> {
    pub fn new(
        key: String,
        state: &Arc<T>,
        registry: &Arc<Mutex<HashMap<String, Arc<T>>>>,
    ) -> Self {
        Self {
            key,
            expected: Some(Arc::downgrade(state)),
            registry: Arc::clone(registry),
        }
    }

    pub async fn run(mut self, game_loop: impl Future<Output = ()>) {
        self.expected = None;
        drop(self);
        game_loop.await;
    }
}

impl<T> Drop for GameLoopRegistration<T> {
    fn drop(&mut self) {
        let Some(expected) = self.expected.take() else {
            return;
        };
        let removed = {
            let mut registry = match self.registry.lock() {
                Ok(registry) => registry,
                Err(poisoned) => {
                    // 只清理匹配的索引，不读取牌局内容，也不清除中毒标记。
                    tracing::warn!("game loop registry poisoned during unstarted cleanup");
                    poisoned.into_inner()
                }
            };
            if registry
                .get(&self.key)
                .is_some_and(|current| expected.ptr_eq(&Arc::downgrade(current)))
            {
                registry.remove(&self.key)
            } else {
                None
            }
        };
        // 状态析构可能还有自己的清理，不能持有索引锁调用。
        drop(removed);
    }
}

#[cfg(test)]
mod tests;
