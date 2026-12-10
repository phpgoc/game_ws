use super::*;
use crate::runtime::listener_events::{ListenerEvent, ListenerEvents};
use futures_util::FutureExt;
use std::future::pending;
use tokio::{task::JoinSet, time::Instant};

#[tokio::test(start_paused = true)]
async fn completed_connections_are_reaped_during_backoff_without_delaying_retry() {
    let mut retry = AcceptRetry::new();
    assert_eq!(retry.failed(), ACCEPT_RETRY_MIN_DELAY);
    let mut connections = JoinSet::new();
    connections.spawn(async {
        tokio::time::sleep(Duration::from_millis(20)).await;
    });
    let mut events = ListenerEvents::new();
    let start = Instant::now();
    assert!(matches!(
        events.next(retry.wait(), &mut connections, pending()).await,
        ListenerEvent::Reaped(Ok(()))
    ));
    assert_eq!(start.elapsed(), Duration::from_millis(20));
    assert!(retry.wait().now_or_never().is_none());
    tokio::time::advance(Duration::from_millis(80)).await;
    assert!(matches!(
        events.next(retry.wait(), &mut connections, pending()).await,
        ListenerEvent::Accepted(())
    ));
    assert_eq!(start.elapsed(), ACCEPT_RETRY_MIN_DELAY);
    retry.retry();
    assert!(!retry.is_waiting());
    assert!(retry.wait().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn repeated_accept_failures_back_off_to_cap_and_success_resets_delay() {
    let mut retry = AcceptRetry::new();
    let mut expected = ACCEPT_RETRY_MIN_DELAY;
    for _ in 0..16 {
        assert_eq!(retry.failed(), expected);
        let started = Instant::now();
        retry.wait().await;
        assert_eq!(started.elapsed(), expected);
        retry.retry();
        expected = expected.saturating_mul(2).min(ACCEPT_RETRY_MAX_DELAY);
    }
    retry.reset();
    assert_eq!(retry.failed(), ACCEPT_RETRY_MIN_DELAY);
    retry.reset();
    assert!(!retry.is_waiting());
}
