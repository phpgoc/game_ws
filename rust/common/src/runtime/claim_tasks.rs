//! 牌桌与官方 P2P 共用占房清理逻辑。每个运行实例独立计数、限流和排空。
use std::{
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    task::AbortHandle,
    time::Instant,
};

pub(crate) const MAX_RELEASES: usize = 16;
// 容纳默认连接上限及一轮断线保留。限制整个生命周期，而非满载时丢弃退房清理。
const MAX_TRACKED_CLAIMS: usize = 8_192;
const RELEASE_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_millis(100);
const MAX_RETRY: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct ClaimTasks {
    pending: AtomicUsize,
    finished: Notify,
    slots: OnceLock<Semaphore>,
    reservations: OnceLock<Arc<Semaphore>>,
    shutdown_deadline: OnceLock<Instant>,
    failed: AtomicUsize,
}

struct TaskCompletion(Arc<ClaimTasks>);

impl Drop for TaskCompletion {
    fn drop(&mut self) {
        if self.0.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.finished.notify_one();
        }
    }
}

impl ClaimTasks {
    pub(crate) fn reserve(&self) -> Option<OwnedSemaphorePermit> {
        self.reservations
            .get_or_init(|| Arc::new(Semaphore::new(MAX_TRACKED_CLAIMS)))
            .clone()
            .try_acquire_owned()
            .ok()
    }

    #[cfg(test)]
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            reservations: OnceLock::from(Arc::new(Semaphore::new(capacity))),
            ..Self::default()
        }
    }

    pub(crate) fn spawn(
        self: &Arc<Self>,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Option<AbortHandle> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!("cannot schedule official room claim work without a Tokio runtime");
            return None;
        };
        self.pending.fetch_add(1, Ordering::AcqRel);
        // 首次轮询前就被取消的定时器也要归还计数。
        let completion = TaskCompletion(Arc::clone(self));
        let task = runtime.spawn(async move {
            let _completion = completion;
            work.await;
        });
        Some(task.abort_handle())
    }

    pub(crate) fn begin_shutdown(&self) {
        self.shutdown_deadline
            .get_or_init(|| Instant::now() + RELEASE_TIMEOUT);
    }

    // 排队也计时；停服后新开始的释放和异常退房的兜底任务都不能续期。
    pub(crate) async fn release<E, F: Future<Output = Result<bool, E>>>(
        &self,
        work: impl Fn() -> F,
    ) {
        let deadline = self
            .shutdown_deadline
            .get()
            .copied()
            .unwrap_or_else(|| Instant::now() + RELEASE_TIMEOUT);
        let result = tokio::time::timeout_at(deadline, async {
            let slots = self.slots.get_or_init(|| Semaphore::new(MAX_RELEASES));
            let mut delay = FIRST_RETRY;
            let mut retried = false;
            loop {
                let permit = slots
                    .acquire()
                    .await
                    .expect("claim release slots never close");
                // timeout_at 在截止时仍可能先轮询 work，不能再向缓存发起请求。
                if Instant::now() >= deadline {
                    return false;
                }
                // Ok(false) 是占用已变化或已释放，不应继续重试。
                if work().await.is_ok() {
                    return true;
                }
                drop(permit);
                if self.shutdown_deadline.get().is_some() {
                    // 停服时仍只立即重试一次，给同批其他房间留出清理时间。
                    if retried {
                        return false;
                    }
                } else {
                    // 故障期间错开同一笔清理的请求，等待时让其他账号也能退房。
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(MAX_RETRY);
                }
                retried = true;
            }
        })
        .await;
        if !matches!(result, Ok(true)) {
            self.record_failure();
        }
    }

    pub(crate) fn record_failure(&self) {
        if self.shutdown_deadline.get().is_some() {
            self.failed.fetch_add(1, Ordering::Relaxed);
        } else {
            tracing::warn!("failed to release official room claim");
        }
    }

    pub(crate) async fn drain(&self) {
        loop {
            let finished = self.finished.notified();
            if self.pending.load(Ordering::Acquire) == 0 {
                break;
            }
            finished.await;
        }
        let failed = self.failed.swap(0, Ordering::Relaxed);
        if failed != 0 {
            tracing::warn!(failed, "official room releases unconfirmed at shutdown");
        }
    }
}

#[cfg(test)]
#[path = "tests/claim_tasks.rs"]
mod tests;
