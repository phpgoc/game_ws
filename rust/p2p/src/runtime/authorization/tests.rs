use std::{
    panic::AssertUnwindSafe,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use futures_util::FutureExt;

use super::*;

struct DropGuard(Arc<AtomicBool>);

impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn queueing_and_query_share_one_deadline_and_release_the_slot() {
    let slots = Arc::new(Semaphore::new(1));
    let occupied = slots.clone().acquire_owned().await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let calls = calls.clone();
        let dropped = dropped.clone();
        move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            let guard = DropGuard(dropped.clone());
            Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            })
        }
    }));
    let mut query = Box::pin(turn_allowed(&options, slots.clone(), None));
    let start = tokio::time::Instant::now();
    assert!(futures_util::poll!(&mut query).is_pending());
    tokio::time::advance(Duration::from_secs(9)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "queued checks must not be constructed"
    );
    drop(occupied);
    assert!(futures_util::poll!(&mut query).is_pending());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(!query.await);
    assert_eq!(start.elapsed(), AUTHORIZATION_TIMEOUT);
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test(start_paused = true)]
async fn queue_timeout_never_constructs_a_query_and_removes_the_waiter() {
    let slots = Arc::new(Semaphore::new(1));
    let occupied = slots.clone().acquire_owned().await.unwrap();
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new(|_| {
        panic!("a timed-out waiter must not construct the permission query")
    }));
    assert!(!turn_allowed(&options, slots.clone(), None).await);
    drop(occupied);
    let available = slots
        .clone()
        .try_acquire_owned()
        .expect("expired waiter releases its queue position");
    drop(available);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn closed_admission_rejects_without_constructing_permission_work() {
    let slots = Arc::new(Semaphore::new(1));
    slots.close();
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new(|_| {
        panic!("closed admission must not construct permission work")
    }));
    assert!(!turn_allowed(&options, slots, None).await);
}

#[tokio::test(start_paused = true)]
async fn expired_waiter_does_not_start_when_capacity_arrives_before_its_next_poll() {
    let slots = Arc::new(Semaphore::new(1));
    let occupied = slots.clone().acquire_owned().await.unwrap();
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new(|_| {
        panic!("capacity becoming ready after the deadline must not start a query")
    }));
    let mut query = Box::pin(turn_allowed(&options, slots.clone(), None));
    assert!(futures_util::poll!(&mut query).is_pending());
    tokio::time::advance(AUTHORIZATION_TIMEOUT).await;
    drop(occupied);
    assert!(!query.await);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn constructor_and_future_panics_both_return_the_permission_slot() {
    let slots = Arc::new(Semaphore::new(1));
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new(|session| {
        assert_ne!(
            session.as_deref(),
            Some("constructor-panic"),
            "test constructor panic"
        );
        Box::pin(async move {
            assert_ne!(
                session.as_deref(),
                Some("future-panic"),
                "test future panic"
            );
            true
        })
    }));
    for session in ["constructor-panic", "future-panic"] {
        assert!(
            AssertUnwindSafe(turn_allowed(&options, slots.clone(), Some(session.into())))
                .catch_unwind()
                .await
                .is_err()
        );
        assert_eq!(slots.available_permits(), 1);
    }
    assert!(turn_allowed(&options, slots, Some("healthy".into())).await);
}

#[tokio::test(start_paused = true)]
async fn a_ready_result_after_the_deadline_does_not_grant_permission() {
    let slots = Arc::new(Semaphore::new(1));
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new(|_| {
        Box::pin(async {
            tokio::time::advance(AUTHORIZATION_TIMEOUT).await;
            true
        })
    }));
    assert!(!turn_allowed(&options, slots.clone(), None).await);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn self_hosted_runtime_does_not_wait_for_permission_admission() {
    let slots = Arc::new(Semaphore::new(0));
    assert!(
        turn_allowed(&P2pRuntimeOptions::default(), slots, None)
            .now_or_never()
            .unwrap()
    );
}
