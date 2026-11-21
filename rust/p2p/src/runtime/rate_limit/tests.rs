use super::*;
use std::time::Duration;

fn exhaust(limiter: &mut MessageRateLimiter, now: Instant, count: usize) {
    for _ in 0..count {
        assert!(limiter.allow_at(now));
    }
    assert!(!limiter.allow_at(now));
}

#[test]
fn initial_burst_is_sixty_and_rejected_messages_do_not_restore_capacity() {
    let mut limiter = MessageRateLimiter::new();
    let now = limiter.last_refill;
    exhaust(&mut limiter, now, 60);
    for _ in 0..100 {
        assert!(!limiter.allow_at(now));
    }
}

#[test]
fn tokens_refill_at_thirty_messages_per_second() {
    let mut limiter = MessageRateLimiter::new();
    let now = limiter.last_refill;
    exhaust(&mut limiter, now, 60);
    exhaust(&mut limiter, now + Duration::from_millis(500), 15);
    exhaust(&mut limiter, now + Duration::from_secs(1), 15);
}

#[test]
fn rejected_messages_preserve_fractional_refill() {
    let mut limiter = MessageRateLimiter::new();
    let now = limiter.last_refill;
    exhaust(&mut limiter, now, 60);
    for milliseconds in [10, 20, 30] {
        assert!(!limiter.allow_at(now + Duration::from_millis(milliseconds)));
    }
    assert!(limiter.allow_at(now + Duration::from_millis(34)));
    assert!(!limiter.allow_at(now + Duration::from_millis(34)));
}

#[test]
fn idle_time_does_not_accumulate_more_than_sixty_messages() {
    let mut limiter = MessageRateLimiter::new();
    let later = limiter.last_refill + Duration::from_secs(3600);
    exhaust(&mut limiter, later, 60);
}

#[test]
fn independent_connections_have_independent_capacity() {
    let mut first = MessageRateLimiter::new();
    let now = first.last_refill;
    exhaust(&mut first, now, 60);
    let mut second = MessageRateLimiter::new();
    let now = second.last_refill;
    exhaust(&mut second, now, 60);
}
