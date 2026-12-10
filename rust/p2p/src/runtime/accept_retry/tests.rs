use super::*;
use futures_util::FutureExt;
use tokio::{sync::watch, task::JoinSet};

#[tokio::test(start_paused = true)]
async fn reaping_connections_does_not_restart_the_accept_retry_deadline() {
    let mut retry = AcceptRetry::new();
    assert_eq!(retry.failed(), ACCEPT_RETRY_MIN_DELAY);
    let started = Instant::now();
    let mut connections = JoinSet::new();
    // 模拟监听循环不断回收完成任务，每次 select 都会重新创建等待 Future。
    for _ in 0..4 {
        connections.spawn(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
        });
        tokio::select! {
            biased;
            _ = retry.wait() => panic!("backoff elapsed before its original deadline"),
            result = connections.join_next() => result.unwrap().unwrap(),
        }
    }
    assert_eq!(started.elapsed(), Duration::from_millis(80));
    assert!(retry.wait().now_or_never().is_none());
    tokio::time::advance(Duration::from_millis(20)).await;
    assert!(
        retry.wait().now_or_never().is_some(),
        "completed connections must not postpone the original 100 ms deadline"
    );
    retry.retry();
    assert!(!retry.is_waiting());
    assert!(retry.wait().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn overdue_retry_is_ready_immediately_after_long_connection_cleanup() {
    let mut retry = AcceptRetry::new();
    retry.failed();
    assert!(retry.wait().now_or_never().is_none());
    tokio::time::advance(ACCEPT_RETRY_MAX_DELAY).await;
    let resumed = Instant::now();
    retry.wait().await;
    assert_eq!(resumed.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn repeated_failures_back_off_to_the_cap_and_success_resets_the_sequence() {
    let mut retry = AcceptRetry::new();
    assert!(!retry.is_waiting());
    assert!(retry.wait().now_or_never().is_none());
    let mut expected = ACCEPT_RETRY_MIN_DELAY;
    for _ in 0..16 {
        assert_eq!(retry.failed(), expected);
        assert!(retry.is_waiting());
        let start = Instant::now();
        retry.wait().await;
        assert_eq!(start.elapsed(), expected);
        retry.retry();
        assert!(!retry.is_waiting());
        expected = expected.saturating_mul(2).min(ACCEPT_RETRY_MAX_DELAY);
    }
    retry.reset();
    assert_eq!(retry.failed(), ACCEPT_RETRY_MIN_DELAY);
    retry.reset();
    assert!(!retry.is_waiting());
    assert!(retry.wait().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn stop_preempts_even_a_maximum_accept_backoff() {
    let mut retry = AcceptRetry::new();
    for _ in 0..16 {
        retry.failed();
    }
    let (stop, mut signal) = watch::channel(false);
    let start = Instant::now();
    let waiting = async {
        tokio::select! {
            biased;
            _ = crate::runtime::wait_for_stop(&mut signal) => true,
            _ = retry.wait() => false,
        }
    };
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    stop.send_replace(true);
    assert!(waiting.await);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn elapsed_retry_and_ready_cleanup_alternate_without_postponing_the_deadline() {
    use crate::runtime::listener_events::{ListenerEvent, ListenerEvents};
    use std::future::{pending, ready};

    let mut events = ListenerEvents::new();
    let mut connections = JoinSet::new();
    let completed: Vec<_> = (0..8).map(|_| connections.spawn(async {})).collect();
    while completed.iter().any(|task| !task.is_finished()) {
        tokio::task::yield_now().await;
    }
    // 先使下一次轮到回收，验证退避期满时仍至多让出一次处理机会。
    assert!(matches!(
        events.next(ready(()), &mut connections, pending()).await,
        ListenerEvent::Accepted(())
    ));
    let mut retry = AcceptRetry::new();
    retry.failed();
    tokio::time::advance(ACCEPT_RETRY_MIN_DELAY).await;
    let elapsed = Instant::now();
    assert!(matches!(
        events.next(retry.wait(), &mut connections, pending()).await,
        ListenerEvent::Reaped(Ok(()))
    ));
    assert!(matches!(
        events.next(retry.wait(), &mut connections, pending()).await,
        ListenerEvent::Accepted(())
    ));
    assert_eq!(elapsed.elapsed(), Duration::ZERO);
    assert_eq!(connections.len(), 7);
}
