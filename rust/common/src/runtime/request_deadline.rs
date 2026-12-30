use std::{future::poll_fn, task::Poll, time::Duration};

use tokio::time::{Instant, timeout_at};

/// 一条入站请求只计一次排队、鉴权和等锁时间。允许先复核会话再进行 JOIN / START 鉴权。
#[derive(Clone, Copy)]
pub(super) struct RequestDeadline(Instant);

impl RequestDeadline {
    pub(super) fn from_enqueue(queued_at: Instant) -> Self {
        Self(queued_at + Duration::from_secs(30))
    }

    pub(super) fn expired(self) -> bool {
        Instant::now() >= self.0
    }

    /// timeout_at 会先轮询内部任务。锁和计时器同时就绪时，过期请求不能再取锁。
    /// 若任务在同一次轮询内已提交变更并返回通知，调用方仍须按序投递。
    pub(super) async fn run<T>(self, work: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(work);
        timeout_at(
            self.0,
            poll_fn(|cx| {
                if self.expired() {
                    return Poll::Ready(None);
                }
                work.as_mut().poll(cx).map(Some)
            }),
        )
        .await
        .ok()?
    }
}
