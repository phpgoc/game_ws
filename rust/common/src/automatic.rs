//! 给自动操作的排队与计算共用一个期限，逾期交给各游戏的裁判兜底。

use std::{
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::Semaphore,
    task::JoinHandle,
    time::{Instant, sleep, sleep_until},
};

const AUTOMATIC_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
const TURN_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// 仅对仍有效的回合提交结果。`Current(None)` 表示使用游戏的兜底动作。
pub enum AutomaticCalculation<T> {
    Current(Option<T>),
    Stale,
}

pub async fn calculate_automatic_action<T: Send + 'static, Check: Future<Output = bool> + Send>(
    slots: Arc<Semaphore>,
    is_current: impl Fn() -> Check,
    calculate: impl FnOnce() -> Option<T> + Send + 'static,
) -> AutomaticCalculation<T> {
    use AutomaticCalculation::{Current, Stale};

    let deadline = Instant::now() + AUTOMATIC_ACTION_TIMEOUT;
    let work = async {
        let Ok(permit) = slots.acquire_owned().await else {
            return Current(None);
        };
        if !is_current().await {
            return Stale;
        }
        let mut worker = AbortQueuedWorker(tokio::task::spawn_blocking(move || {
            // 工作开始后即使房间先走了兜底，也要持有许可到计算结束。
            let _permit = permit;
            // 在计算线程内隔离，超时或换回合导致宿主不再接收结果时，
            // 异常载荷仍会被安全释放，不会留给已丢弃的 JoinHandle 析构。
            catch_unwind(AssertUnwindSafe(move || {
                if Instant::now() >= deadline {
                    return None;
                }
                calculate()
            }))
            .map_err(|panic| {
                crate::callback::discard_callback_panic(panic);
                "panic"
            })
        }));
        let outcome = (&mut worker.0).await.unwrap_or_else(|error| {
            let failure_kind = if error.is_panic() {
                "panic"
            } else {
                "cancelled"
            };
            if error.is_panic() {
                crate::callback::discard_callback_panic(error.into_panic());
            }
            Err(failure_kind)
        });
        Current(outcome.unwrap_or_else(|failure_kind| {
            tracing::warn!(failure_kind, "automatic action calculation failed");
            None
        }))
    };
    let stale = async {
        loop {
            sleep(TURN_CHECK_INTERVAL).await;
            if !is_current().await {
                return Stale;
            }
        }
    };
    tokio::select! {
        biased;
        _ = sleep_until(deadline) => {
            tracing::debug!("automatic action calculation timed out, using fallback");
            Current(None)
        },
        result = work => result,
        result = stale => result,
    }
}

struct AbortQueuedWorker<T>(JoinHandle<T>);

impl<T> Drop for AbortQueuedWorker<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests;
