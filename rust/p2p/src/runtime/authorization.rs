use std::sync::Arc;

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
    let deadline = tokio::time::Instant::now() + AUTHORIZATION_TIMEOUT;
    let result = tokio::time::timeout_at(deadline, async {
        let Ok(_permit) = permission_slots.acquire_owned().await else {
            return false;
        };
        // Timeout 可能先轮询恰好就绪的名额，必须在构造查询前复查截止时间。
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        // 取得名额后才构造上游查询；排队与查询共用同一个截止时间。
        checker(session_id).await
    })
    .await;
    let expired = tokio::time::Instant::now() >= deadline;
    #[cfg(feature = "official")]
    if result.is_err() || expired {
        tracing::warn!("P2P TURN permission lookup timed out");
    }
    !expired && result.unwrap_or(false)
}

#[cfg(test)]
mod tests;
