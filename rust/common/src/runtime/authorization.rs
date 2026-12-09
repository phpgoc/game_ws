use std::{future::Future, time::Duration};

use anyhow::Context;
use tokio::sync::Semaphore;

/// 排队、构造查询及等待结果共用截止时间；取消和 panic 均自动归还名额。
/// work 必须延迟到取得名额后才构造实际查询，等待名额时不得持有业务锁。
pub(super) async fn run<T>(
    slots: &Semaphore,
    timeout: Duration,
    operation: &'static str,
    work: impl Future<Output = T>,
) -> anyhow::Result<T> {
    tokio::time::timeout(timeout, async {
        let _permit = slots
            .acquire()
            .await
            .context("authorization limit closed")?;
        Ok(work.await)
    })
    .await
    .with_context(|| format!("{operation} authorization timed out"))?
}

#[cfg(test)]
#[path = "tests/authorization.rs"]
mod tests;
