use super::*;
use share_type_public::r#const::ROOM_RECONNECT_GRACE;
use tokio::sync::Notify;

#[path = "tests/admission.rs"]
mod admission;
#[path = "tests/leave.rs"]
mod leave;
#[path = "tests/recovery.rs"]
mod recovery;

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

async fn test_session(context: &DataContext, account: &str) -> (i32, String) {
    context
        .scope(async {
            let user = data::service::user::create(data::input::UserCreateInput {
                name: "owner".into(),
                account: account.into(),
                email: None,
                third_platform: 2,
                avatar_url: "https://example.com/owner.png".into(),
                share_id: 0,
            })
            .await
            .unwrap();
            (
                user.id,
                data::service::cache::set_session(user.id).await.unwrap(),
            )
        })
        .await
        .unwrap()
}

async fn test_reservation() -> Arc<Reservation> {
    Arc::new(Reservation {
        context: test_context().await,
        user: 7,
        owner: "test-owner".to_owned(),
        slot: None,
        release_tasks: Arc::new(ClaimReleaseTasks::default()),
    })
}

#[tokio::test]
async fn delayed_first_wakeup_checks_the_lost_lease_without_waiting_an_extra_period() {
    let context = test_context().await;
    let options = Arc::new(crate::official::runtime_options(context.clone()));
    context.close().await;
    tokio::time::pause();
    for late in [true, false] {
        let mut monitor = Box::pin(wait_for_official_room_lease_loss(options.clone()));
        assert!(futures_util::poll!(&mut monitor).is_pending());
        if late {
            tokio::time::advance(OFFICIAL_ROOM_LEASE_CHECK_INTERVAL * 2 + Duration::from_secs(1))
                .await;
        } else {
            tokio::time::advance(OFFICIAL_ROOM_LEASE_CHECK_INTERVAL - Duration::from_millis(1))
                .await;
            assert!(
                futures_util::poll!(&mut monitor).is_pending(),
                "first check ran early"
            );
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        let result = tokio::time::timeout(Duration::from_millis(2), monitor)
            .await
            .expect("a due lease check must not be discarded on the first wakeup");
        assert!(result.is_err(), "a closed context can no longer own a room");
    }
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
async fn shutdown_releases_online_and_away_seats_after_other_releases_finish() {
    let context = test_context().await;
    let key = test_key();
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let mut claims = Claims::default();
    let tasks = claims.release_tasks.clone();
    let mut users = Vec::new();
    for position in 0..2 {
        let (user, session) = test_session(&context, &format!("peer-{position}")).await;
        users.push(user);
        let owner = format!("owner-{user}");
        let room = WsOccupiedRoom {
            game: key.game.clone(),
            room: key.room.clone(),
        };
        assert_eq!(
            run(
                &context,
                game_room::claim_user_room(user, &session, &room, &owner, None)
            )
            .await
            .unwrap(),
            UserRoomClaimResult::Claimed
        );
        claims.attach(
            &key,
            position,
            position as u64 + 1,
            Arc::new(Reservation {
                context: context.clone(),
                user,
                owner,
                slot: Some(tasks.reserve().unwrap()),
                release_tasks: tasks.clone(),
            }),
        );
    }
    claims.disconnect(
        &state,
        2,
        &Membership {
            key: key.clone(),
            position: 1,
        },
    );
    let timer = claims.away[&key][1]
        .as_ref()
        .unwrap()
        .expiration_task
        .clone()
        .unwrap();
    // 用已经在途的释放占满名额，停服不能绕过它们，也不能保留重连定时器。
    let gate = Semaphore::new(0);
    let mut occupied = Box::pin(occupy_release_slots(&tasks, &gate));
    assert!(futures_util::poll!(&mut occupied).is_pending());
    let mut shutdown = Box::pin(claims.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    tokio::task::yield_now().await;
    assert!(timer.is_finished());
    for &user in &users {
        assert!(
            run(
                &context,
                game_room::owns_user_room(user, &format!("owner-{user}"))
            )
            .await
            .unwrap()
        );
    }
    gate.add_permits(claim_tasks::MAX_RELEASES);
    occupied.await;
    tokio::time::timeout(Duration::from_secs(1), shutdown)
        .await
        .unwrap();
    for &user in &users {
        assert!(
            !run(
                &context,
                game_room::owns_user_room(user, &format!("owner-{user}"))
            )
            .await
            .unwrap()
        );
    }
    context.close().await;
}

async fn occupy_release_slots(tasks: &ClaimReleaseTasks, gate: &Semaphore) {
    futures_util::future::join_all((0..claim_tasks::MAX_RELEASES).map(|_| {
        tasks.release(|| async {
            gate.acquire().await.unwrap().forget();
            Ok::<_, ()>(true)
        })
    }))
    .await;
}

#[tokio::test]
async fn cancelled_leave_keeps_its_place_in_the_release_queue() {
    let context = test_context().await;
    let (user, session) = test_session(&context, "leaving-peer").await;
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let tasks = state.lock().await.claims.release_tasks.clone();
    let (disconnect, _) = watch::channel(false);
    let (sender, _rx) = message_channel(4, MAX_OUTBOUND_BYTES, disconnect);
    let Ok((_, seat)) = authorize(
        &context,
        &state,
        Arc::new(Semaphore::new(1)),
        &test_key(),
        Some(&session),
        &sender,
    )
    .await
    else {
        panic!("a real session must acquire its room");
    };
    let owner = seat.owner.clone();
    let gate = Semaphore::new(0);
    let mut occupied = Box::pin(occupy_release_slots(&tasks, &gate));
    assert!(futures_util::poll!(&mut occupied).is_pending());

    // 退房先排队，另一笔清理随后排队。连接取消时不能把第一笔重新排到队尾。
    let mut leaving = Box::pin(release(seat));
    assert!(futures_util::poll!(&mut leaving).is_pending());
    let mut later = Box::pin(tasks.release(|| async {
        assert!(
            !run(&context, game_room::owns_user_room(user, &owner))
                .await
                .unwrap(),
            "cancelled LEAVE lost the first free release slot"
        );
        Ok::<_, ()>(true)
    }));
    assert!(futures_util::poll!(&mut later).is_pending());
    drop(leaving);
    gate.add_permits(1);
    assert!(futures_util::poll!(&mut occupied).is_pending());
    tokio::time::timeout(Duration::from_secs(1), later)
        .await
        .unwrap();
    gate.add_permits(claim_tasks::MAX_RELEASES - 1);
    occupied.await;
    tasks.drain().await;
    context.close().await;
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
