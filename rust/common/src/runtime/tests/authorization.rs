use super::*;
use futures_util::FutureExt;
use std::{
    panic::AssertUnwindSafe,
    sync::atomic::{AtomicBool, Ordering},
};

#[tokio::test(start_paused = true)]
async fn queued_authorization_expires_without_constructing_a_query() {
    let slots = Semaphore::new(1);
    let held = slots.acquire().await.unwrap();
    let called = AtomicBool::new(false);
    let error = run(&slots, Duration::from_secs(10), "JOIN", async {
        called.store(true, Ordering::SeqCst);
    })
    .await
    .unwrap_err();

    assert_eq!(error.to_string(), "JOIN authorization timed out");
    assert!(!called.load(Ordering::SeqCst));
    assert_eq!(slots.available_permits(), 0);
    drop(held);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test(start_paused = true)]
async fn queue_wait_and_query_share_one_deadline() {
    let slots = Semaphore::new(1);
    let held = slots.acquire().await.unwrap();
    let called = AtomicBool::new(false);
    let mut query = Box::pin(run(&slots, Duration::from_secs(10), "START", async {
        called.store(true, Ordering::SeqCst);
        std::future::pending::<()>().await;
    }));
    assert!(query.as_mut().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(!called.load(Ordering::SeqCst));

    drop(held);
    assert!(query.as_mut().now_or_never().is_none());
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(slots.available_permits(), 0);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        query.await.unwrap_err().to_string(),
        "START authorization timed out"
    );
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn cancellation_and_query_panic_return_authorization_capacity() {
    let slots = Semaphore::new(1);
    let mut pending = Box::pin(run(
        &slots,
        Duration::from_secs(10),
        "JOIN",
        std::future::pending::<()>(),
    ));
    assert!(pending.as_mut().now_or_never().is_none());
    assert_eq!(slots.available_permits(), 0);
    drop(pending);
    assert_eq!(slots.available_permits(), 1);

    let panic = AssertUnwindSafe(run(&slots, Duration::from_secs(10), "JOIN", async {
        panic!("test authorization query panic");
    }))
    .catch_unwind()
    .await;
    assert!(panic.is_err());
    assert_eq!(slots.available_permits(), 1);
    assert!(
        run(&slots, Duration::from_secs(10), "JOIN", async { true })
            .await
            .unwrap()
    );
}
