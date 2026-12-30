use super::*;
use share_type_public::r#const::ROOM_RECONNECT_GRACE;

#[path = "tests/admission.rs"]
mod admission;

fn test_key() -> RoomKey {
    RoomKey {
        game: "xiangqi".to_owned(),
        room: "reconnect-churn".to_owned(),
    }
}

async fn test_context() -> DataContext {
    DataContext::connect(&data::config::DataConfig {
        database_url: "sqlite::memory:".into(),
        max_connections: 1,
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn test_reservation() -> Arc<Reservation> {
    Arc::new(Reservation {
        context: test_context().await,
        user: 7,
        owner: "test-owner".to_owned(),
        released: true,
        release_tasks: Arc::new(ClaimReleaseTasks::default()),
    })
}

#[tokio::test]
async fn repeated_reconnects_cancel_each_previous_expiration_task() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let key = test_key();
    let membership = Membership {
        key: key.clone(),
        position: 0,
    };
    let reservation = test_reservation().await;
    tokio::time::pause();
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

#[tokio::test]
async fn expiration_after_reconnect_grace_removes_the_away_seat() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let key = test_key();
    let membership = Membership {
        key: key.clone(),
        position: 0,
    };
    let reservation = test_reservation().await;
    tokio::time::pause();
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

    let releases = Arc::clone(&state.lock().await.claims.release_tasks);
    tokio::time::advance(ROOM_RECONNECT_GRACE - Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert!(!timer.is_finished());
    assert!(state.lock().await.claims.away.contains_key(&key));
    // 暂停时的时钟可能处在毫秒刻度之间。等待实际任务完成而非猜测调度轮数。
    tokio::time::timeout(Duration::from_millis(3), releases.drain())
        .await
        .expect("the reservation must expire at the grace deadline");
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
