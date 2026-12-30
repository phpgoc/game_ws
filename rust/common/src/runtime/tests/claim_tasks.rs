use super::*;
use std::sync::atomic::AtomicBool;

#[tokio::test(start_paused = true)]
async fn transient_cache_outage_does_not_strand_a_departed_player() {
    let tasks = ClaimTasks::default();
    let occupied = AtomicBool::new(true);
    let start = Instant::now();
    let attempts = AtomicUsize::new(0);
    tasks
        .release(|| async {
            attempts.fetch_add(1, Ordering::Relaxed);
            if start.elapsed() < Duration::from_secs(2) {
                return Err(());
            }
            Ok(occupied.swap(false, Ordering::Relaxed))
        })
        .await;
    assert!(
        !occupied.load(Ordering::Relaxed),
        "a recovered cache still holds the seat"
    );
    assert!(start.elapsed() < RELEASE_TIMEOUT);
    assert!(
        attempts.load(Ordering::Relaxed) <= 8,
        "retries must be spaced out"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_wakes_background_recovery_and_shares_the_remaining_deadline() {
    let tasks = Arc::new(ClaimTasks::with_capacity(1));
    let stopping = Arc::new(AtomicBool::new(false));
    let (started, mut attempts) = tokio::sync::mpsc::unbounded_channel();
    let mut slot = tasks.reserve();
    let signal = stopping.clone();
    tasks
        .release_tracked(&mut slot, move || {
            let stopping = signal.load(Ordering::Relaxed);
            started.send(Instant::now()).unwrap();
            async move {
                if stopping {
                    std::future::pending::<()>().await;
                }
                Err::<bool, _>(())
            }
        })
        .await;
    assert!(slot.is_none());
    while attempts.try_recv().is_ok() {}
    let mut previous = Instant::now();
    for delay in [2, 4, 8, 16, 30, 30] {
        let now = attempts.recv().await.unwrap();
        assert_eq!(now - previous, Duration::from_secs(delay));
        previous = now;
    }
    assert!(tasks.reserve().is_none());
    stopping.store(true, Ordering::Relaxed);
    let stop = Instant::now();
    tasks.begin_shutdown();
    tokio::time::timeout(RELEASE_TIMEOUT + Duration::from_millis(2), tasks.drain())
        .await
        .unwrap();
    assert_eq!(
        attempts.try_recv().unwrap(),
        stop,
        "shutdown must interrupt the 30s sleep"
    );
    assert!(attempts.try_recv().is_err());
    assert!(tasks.reserve().is_some());
}

#[tokio::test(start_paused = true)]
async fn persistent_failure_keeps_one_deadline_and_stops_on_shutdown() {
    let tasks = ClaimTasks::default();
    for shutdown in [false, true] {
        if shutdown {
            tasks.begin_shutdown();
        }
        let attempts = AtomicUsize::new(0);
        let start = Instant::now();
        tasks
            .release(|| async {
                assert!(start.elapsed() < RELEASE_TIMEOUT);
                attempts.fetch_add(1, Ordering::Relaxed);
                Err::<bool, _>(())
            })
            .await;
        if shutdown {
            assert_eq!(attempts.load(Ordering::Relaxed), 2);
            assert_eq!(start.elapsed(), Duration::ZERO);
        } else {
            assert!(attempts.load(Ordering::Relaxed) <= 10);
            assert!(start.elapsed() <= RELEASE_TIMEOUT + Duration::from_millis(1));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn retries_yield_capacity_to_other_departures_and_stop_at_owner_mismatch() {
    let tasks = ClaimTasks::default();
    let recovered = AtomicBool::new(false);
    let attempts = AtomicUsize::new(0);
    let mut outage = Box::pin(futures_util::future::join_all((0..MAX_RELEASES).map(
        |_| {
            tasks.release(|| async {
                attempts.fetch_add(1, Ordering::Relaxed);
                // 后来占用这个座位的已是另一个 owner，不能继续重试。
                if recovered.load(Ordering::Relaxed) {
                    Ok(false)
                } else {
                    Err(())
                }
            })
        },
    )));
    assert!(futures_util::poll!(&mut outage).is_pending());
    let before = attempts.load(Ordering::Relaxed);
    let mut other = Box::pin(tasks.release(|| async { Ok::<_, ()>(true) }));
    assert!(
        futures_util::poll!(&mut other).is_ready(),
        "retry sleep retained a cache slot"
    );
    recovered.store(true, Ordering::Relaxed);
    outage.await;
    assert_eq!(attempts.load(Ordering::Relaxed), before + MAX_RELEASES);
}
