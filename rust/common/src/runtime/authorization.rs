use std::{
    future::{Future, poll_fn},
    task::Poll,
    time::Duration,
};

use anyhow::Context;
use tokio::{sync::Semaphore, time::Instant};

/// 排队、构造查询及等待结果共用截止时间；取消和 panic 均自动归还名额。
/// work 必须延迟到取得名额后才构造实际查询，等待名额时不得持有业务锁。
pub(super) async fn run<T>(
    slots: &Semaphore,
    timeout: Duration,
    operation: &'static str,
    work: impl Future<Output = T>,
) -> anyhow::Result<T> {
    let deadline = Instant::now() + timeout;
    let result = tokio::time::timeout_at(deadline, async {
        let _permit = slots
            .acquire()
            .await
            .context("authorization limit closed")?;
        tokio::pin!(work);
        poll_fn(|context| {
            // work 内可能正在等待处理器锁。名额或锁恰好就绪时，Timeout
            // 可能先推进 work，必须在每次继续轮询前复查同一个截止时间。
            if Instant::now() >= deadline {
                return Poll::Ready(Err(anyhow::anyhow!("{operation} authorization timed out")));
            }
            work.as_mut().poll(context).map(Ok)
        })
        .await
    })
    .await;
    if Instant::now() >= deadline {
        anyhow::bail!("{operation} authorization timed out");
    }
    result.with_context(|| format!("{operation} authorization timed out"))?
}

#[cfg(test)]
#[path = "tests/authorization.rs"]
mod tests;
