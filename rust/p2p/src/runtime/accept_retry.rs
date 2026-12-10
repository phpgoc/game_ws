use std::time::Duration;

use tokio::time::Instant;

use super::{ACCEPT_RETRY_MAX_DELAY, ACCEPT_RETRY_MIN_DELAY};

pub(super) struct AcceptRetry {
    next_delay: Duration,
    deadline: Option<Instant>,
}

impl AcceptRetry {
    pub(super) fn new() -> Self {
        Self {
            next_delay: ACCEPT_RETRY_MIN_DELAY,
            deadline: None,
        }
    }

    pub(super) fn is_waiting(&self) -> bool {
        self.deadline.is_some()
    }

    pub(super) fn failed(&mut self) -> Duration {
        let delay = self.next_delay;
        self.deadline = Some(Instant::now() + delay);
        self.next_delay = delay.saturating_mul(2).min(ACCEPT_RETRY_MAX_DELAY);
        delay
    }

    pub(super) async fn wait(&self) {
        if let Some(deadline) = self.deadline {
            // 回收连接任务会取消本次 select，但不能重新开始整个退避周期。
            tokio::time::sleep_until(deadline).await;
        } else {
            std::future::pending().await
        }
    }

    pub(super) fn retry(&mut self) {
        self.deadline = None;
    }

    pub(super) fn reset(&mut self) {
        self.next_delay = ACCEPT_RETRY_MIN_DELAY;
        self.deadline = None;
    }
}

#[cfg(test)]
mod tests;
