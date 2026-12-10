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

#[tokio::test(start_paused = true)]
async fn expired_admission_does_not_poll_work_when_capacity_becomes_ready() {
    for operation in ["JOIN", "START"] {
        let slots = Semaphore::new(1);
        let held = slots.acquire().await.unwrap();
        let called = AtomicBool::new(false);
        let mut query = Box::pin(run(&slots, Duration::from_secs(10), operation, async {
            called.store(true, Ordering::SeqCst);
            true
        }));
        assert!(query.as_mut().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(10)).await;
        drop(held);
        let result = query.await;
        assert!(
            !called.load(Ordering::SeqCst),
            "expired {operation} must not construct work"
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("{operation} authorization timed out")
        );
        assert_eq!(slots.available_permits(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn expired_handler_lock_wait_does_not_construct_a_query() {
    for operation in ["JOIN", "START"] {
        let slots = Semaphore::new(1);
        let handler = tokio::sync::Mutex::new(());
        let held = handler.lock().await;
        let called = AtomicBool::new(false);
        let mut query = Box::pin(run(&slots, Duration::from_secs(10), operation, async {
            let _handler = handler.lock().await;
            called.store(true, Ordering::SeqCst);
            true
        }));
        assert!(query.as_mut().now_or_never().is_none());
        assert_eq!(slots.available_permits(), 0);
        tokio::time::advance(Duration::from_secs(10)).await;
        drop(held);
        let result = query.await;
        assert!(
            !called.load(Ordering::SeqCst),
            "expired {operation} lock wait must not start a query"
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("{operation} authorization timed out")
        );
        assert_eq!(slots.available_permits(), 1);
        assert!(handler.try_lock().is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn ready_authorization_result_at_the_deadline_is_not_accepted() {
    for operation in ["JOIN", "START"] {
        let slots = Semaphore::new(1);
        let result = run(&slots, Duration::from_secs(10), operation, async {
            tokio::time::advance(Duration::from_secs(10)).await;
            true
        })
        .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("{operation} authorization timed out")
        );
        assert_eq!(slots.available_permits(), 1);
    }
}

#[tokio::test]
async fn closed_admission_keeps_its_error_and_does_not_poll_work() {
    let slots = Semaphore::new(1);
    slots.close();
    let called = AtomicBool::new(false);
    let error = run(&slots, Duration::from_secs(10), "JOIN", async {
        called.store(true, Ordering::SeqCst);
    })
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "authorization limit closed");
    assert!(!called.load(Ordering::SeqCst));
}
