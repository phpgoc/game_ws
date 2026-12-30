use std::{future::poll_fn, sync::Arc, task::Poll};

use tokio::sync::Semaphore;

use super::{AUTHORIZATION_TIMEOUT, P2pRuntimeOptions};

pub(super) async fn turn_allowed(
    options: &P2pRuntimeOptions,
    permission_slots: Arc<Semaphore>,
    session_id: Option<String>,
) -> bool {
    let Some(checker) = &options.turn_permission_checker else {
        return true;
    };
    let result = bounded(permission_slots, async { checker(session_id).await }).await;
    #[cfg(feature = "official")]
    if result.is_none() {
        tracing::warn!("P2P TURN permission lookup timed out");
    }
    result.unwrap_or(false)
}

/// 预检、入房和信令的占房复核共享额度。调用者在 work 内构造查询，排队不持有房间锁。
pub(super) async fn bounded<T>(slots: Arc<Semaphore>, work: impl Future<Output = T>) -> Option<T> {
    let deadline = tokio::time::Instant::now() + AUTHORIZATION_TIMEOUT;
    let result = tokio::time::timeout_at(deadline, async {
        let _permit = slots.acquire_owned().await.ok()?;
        tokio::pin!(work);
        poll_fn(|cx| {
            // Timeout 可能在截止时先推进内部 Future，不能再发起下一条缓存查询。
            if tokio::time::Instant::now() >= deadline {
                return Poll::Ready(None);
            }
            work.as_mut().poll(cx).map(Some)
        })
        .await
    })
    .await
    .ok()??;
    (tokio::time::Instant::now() < deadline).then_some(result)
}

#[cfg(test)]
mod tests;
