use tokio::time::Instant;

const MESSAGES_PER_SECOND: f64 = 30.0;
const MESSAGE_BURST: f64 = 60.0;

pub(super) struct MessageRateLimiter {
    tokens: f64,
    last_refill: Instant,
}

impl MessageRateLimiter {
    pub(super) fn new() -> Self {
        Self {
            tokens: MESSAGE_BURST,
            last_refill: Instant::now(),
        }
    }

    pub(super) fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * MESSAGES_PER_SECOND).min(MESSAGE_BURST);
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[cfg(test)]
mod tests;
