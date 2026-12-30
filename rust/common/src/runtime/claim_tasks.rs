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
    sync::{Notify, Semaphore},
    task::AbortHandle,
    time::Instant,
};

pub(crate) const MAX_RELEASES: usize = 16;
const RELEASE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct ClaimTasks {
    pending: AtomicUsize,
    finished: Notify,
    slots: OnceLock<Semaphore>,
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
            let _permit = slots
                .acquire()
                .await
                .expect("claim release slots never close");
            // timeout_at 在截止时仍可能先轮询 work，不能再向缓存发起请求。
            if Instant::now() >= deadline {
                return false;
            }
            // 释放按 owner 比较，重复执行不会误删新房。一次短暂失败可在原期限内重试。
            work().await.is_ok() || (Instant::now() < deadline && work().await.is_ok())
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
