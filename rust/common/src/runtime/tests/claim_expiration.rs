use std::{future::pending, sync::Arc};

use share_type_public::GameId;

use crate::runtime::{
    UserRoomClaim, UserRoomClaimCache, UserRoomClaimFuture, UserRoomClaimOutcome,
    UserRoomClaimReservation, UserRoomClaimTasks,
};
use tokio::sync::{Notify, Semaphore, mpsc};

#[path = "claim_expiration/shutdown.rs"]
mod shutdown;

struct NoopClaimCache;

impl UserRoomClaimCache for NoopClaimCache {
    fn claim(
        &self,
        _claim: UserRoomClaim,
        _session: String,
        _previous: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        Box::pin(async { Ok(UserRoomClaimOutcome::Inactive) })
    }

    fn release(&self, _claim: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }

    fn is_current_session(&self, _user_id: i32, _session_id: String) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }
}

struct DelayedReleaseCache {
    started: Arc<Notify>,
    finish: Arc<Notify>,
}

impl UserRoomClaimCache for DelayedReleaseCache {
    fn claim(
        &self,
        _claim: UserRoomClaim,
        _session: String,
        _previous: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        Box::pin(async { Ok(UserRoomClaimOutcome::Inactive) })
    }

    fn release(&self, _claim: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        let started = Arc::clone(&self.started);
        let finish = Arc::clone(&self.finish);
        Box::pin(async move {
            started.notify_one();
            finish.notified().await;
            Ok(true)
        })
    }

    fn is_current_session(&self, _user_id: i32, _session_id: String) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }
}

fn reservation(tasks: Arc<UserRoomClaimTasks>) -> Arc<UserRoomClaimReservation> {
    Arc::new(
        UserRoomClaimReservation::try_new(
            Arc::new(NoopClaimCache),
            tasks,
            UserRoomClaim {
                user_id: 1,
                game_id: GameId::DOMINOES,
                room_key: "claim-expiration-test".to_owned(),
                owner: "owner".to_owned(),
            },
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn repeated_expiration_replacements_keep_only_the_latest_timer_active() {
    let reservation = reservation(Arc::new(UserRoomClaimTasks::default()));
    let mut timers = Vec::with_capacity(64);
    for _ in 0..64 {
        let timer = tokio::spawn(pending::<()>());
        reservation.replace_expiration_task(timer.abort_handle());
        timers.push(timer);
    }

    let current = timers.pop().expect("the final timer");
    for previous in timers {
        assert!(previous.await.unwrap_err().is_cancelled());
    }
    assert!(!current.is_finished());

    reservation.cancel_expiration_task();
    assert!(current.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn dropping_reservation_aborts_its_expiration_timer() {
    let reservation = reservation(Arc::new(UserRoomClaimTasks::default()));
    let timer = tokio::spawn(pending::<()>());
    reservation.replace_expiration_task(timer.abort_handle());

    drop(reservation);

    assert!(timer.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn claim_task_tracker_counts_cancellation_before_first_poll() {
    let tasks = Arc::new(UserRoomClaimTasks::default());
    let task = tasks
        .spawn(std::future::pending())
        .expect("a Tokio runtime is active");

    task.abort();
    tasks.drain().await;
}

#[tokio::test]
async fn close_games_waits_for_detached_claim_release_work() {
    let registry = crate::runtime::GameRegistry::new();
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let reservation = Arc::new(
        UserRoomClaimReservation::try_new(
            Arc::new(DelayedReleaseCache {
                started: Arc::clone(&started),
                finish: Arc::clone(&finish),
            }),
            Arc::clone(&registry.user_room_claim_tasks),
            UserRoomClaim {
                user_id: 1,
                game_id: GameId::DOMINOES,
                room_key: "claim-shutdown-test".to_owned(),
                owner: "owner".to_owned(),
            },
        )
        .unwrap(),
    );
    drop(reservation);
    started.notified().await;

    let shutdown =
        tokio::spawn(async move { crate::runtime::lifecycle::close_games(&registry).await });
    tokio::task::yield_now().await;
    assert!(!shutdown.is_finished());

    finish.notify_one();
    shutdown.await.expect("shutdown task").expect("close games");
}
