use super::*;
use share_type_public::r#const::ROOM_RECONNECT_GRACE;

fn test_key() -> RoomKey {
    RoomKey {
        game: "xiangqi".to_owned(),
        room: "reconnect-churn".to_owned(),
    }
}

fn test_reservation() -> Arc<Reservation> {
    Arc::new(Reservation {
        user: 7,
        owner: "test-owner".to_owned(),
        released: true,
        release_tasks: Arc::new(ClaimReleaseTasks::default()),
    })
}

#[tokio::test(start_paused = true)]
async fn repeated_reconnects_cancel_each_previous_expiration_task() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let key = test_key();
    let membership = Membership {
        key: key.clone(),
        position: 0,
    };
    let reservation = test_reservation();
    let mut previous_timer: Option<tokio::task::AbortHandle> = None;

    for session in 1..=64 {
        let current_timer = {
            let mut state_guard = state.lock().await;
            state_guard
                .claims
                .attach(&key, 0, session, reservation.clone());
            state_guard.claims.disconnect(&state, session, &membership);
            state_guard
                .claims
                .away
                .get(&key)
                .and_then(|seats| seats[0].as_ref())
                .and_then(|away| away.expiration_task.clone())
                .expect("disconnect registers an expiration task")
        };

        if let Some(previous_timer) = previous_timer {
            tokio::task::yield_now().await;
            assert!(previous_timer.is_finished());
        }
        previous_timer = Some(current_timer);
    }

    let final_timer = previous_timer.expect("at least one disconnect");
    let claims = {
        let mut state = state.lock().await;
        std::mem::take(&mut state.claims)
    };
    claims.shutdown().await;
    tokio::task::yield_now().await;
    assert!(final_timer.is_finished());
}

#[tokio::test(start_paused = true)]
async fn expiration_after_reconnect_grace_removes_the_away_seat() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let key = test_key();
    let membership = Membership {
        key: key.clone(),
        position: 0,
    };
    let reservation = test_reservation();
    let timer = {
        let mut state_guard = state.lock().await;
        state_guard.claims.attach(&key, 0, 1, reservation.clone());
        state_guard.claims.disconnect(&state, 1, &membership);
        state_guard
            .claims
            .away
            .get(&key)
            .and_then(|seats| seats[0].as_ref())
            .and_then(|away| away.expiration_task.clone())
            .expect("disconnect registers an expiration task")
    };

    tokio::time::advance(ROOM_RECONNECT_GRACE).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
        if timer.is_finished() {
            break;
        }
    }

    assert!(timer.is_finished());
    assert!(state.lock().await.claims.away.is_empty());
}

#[tokio::test]
async fn shutdown_waits_for_detached_claim_release_work() {
    let claims = Claims::default();
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let task_started = Arc::clone(&started);
    let task_finish = Arc::clone(&finish);
    claims
        .release_tasks
        .spawn(async move {
            task_started.notify_one();
            task_finish.notified().await;
        })
        .expect("a Tokio runtime is active");
    started.notified().await;

    let shutdown = tokio::spawn(claims.shutdown());
    tokio::task::yield_now().await;
    assert!(!shutdown.is_finished());

    finish.notify_one();
    shutdown.await.expect("claim shutdown task");
}
