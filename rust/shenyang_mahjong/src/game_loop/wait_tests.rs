use super::{coverage_tests::loop_room, *};

async fn waiting_loop_releases_stale_index(paused: bool, replace: bool) {
    let (service, state, loops) = loop_room(30);
    let common = state.lock().unwrap().base.clone();
    common.lock().unwrap().paused = paused;
    if !paused {
        state.lock().unwrap().phase = ShenyangMahjongPhase::Settlement;
    }
    {
        let mut game = state.lock().unwrap();
        game.hands = HashMap::from([
            (0, vec![1, 2, 3]),
            (1, vec![4, 5]),
            (2, vec![6]),
            (3, vec![7, 8]),
        ]);
        game.wall = vec![9, 11, 12];
        game.set_turn_countdown(9);
    }
    let before = format!("{:?}", state.lock().unwrap());
    let senders: SessionSenders = Arc::default();
    let (sender, mut received, _disconnected) = ws_common::session_sender_channel(8);
    senders.lock().await.insert(2, sender);
    let room = service.lock().await;
    start_game_loop(
        "room".into(),
        state.clone(),
        service.clone(),
        senders,
        loops.clone(),
        room.game_loop_guard("room").unwrap(),
    );
    // 当前线程运行后台至服务锁等待；随后排到该锁之后，确保后台已开始。
    tokio::task::yield_now().await;
    drop(room);
    let room = service.lock().await;
    assert!(Arc::strong_count(&state) > 2);
    let replacement = replace.then(|| {
        Arc::new(std::sync::Mutex::new(ShenyangMahjongLoopState::new(
            common.clone(),
        )))
    });
    let replacement_before = replacement
        .as_ref()
        .map(|current| format!("{:?}", current.lock().unwrap()));
    if let Some(current) = &replacement {
        loops.lock().unwrap().insert("room".into(), current.clone());
    } else {
        loops.lock().unwrap().remove("room");
    }
    drop(room);

    tokio::time::timeout(Duration::from_secs(2), async {
        // 房间包装器仍持有旧状态；只要求后台释放自己的一份引用。
        while Arc::strong_count(&state) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stale loop must release its state without waiting for resume or settlement");
    assert_eq!(format!("{:?}", state.lock().unwrap()), before);
    assert!(!common.lock().unwrap().stop_requested());
    assert!(received.try_recv().is_err());
    let room = service.lock().await;
    assert!(room.room_exists("room"));
    assert!(Arc::ptr_eq(
        &room.room_common_state("room").unwrap(),
        &common
    ));
    if let Some(current) = replacement {
        assert!(Arc::ptr_eq(&loops.lock().unwrap()["room"], &current));
        assert_eq!(
            format!("{:?}", current.lock().unwrap()),
            replacement_before.unwrap()
        );
    } else {
        assert!(loops.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn paused_loop_exits_after_index_removal() {
    waiting_loop_releases_stale_index(true, false).await;
}

#[tokio::test]
async fn paused_loop_exits_after_index_replacement() {
    waiting_loop_releases_stale_index(true, true).await;
}

#[tokio::test]
async fn settlement_wait_exits_after_index_removal() {
    waiting_loop_releases_stale_index(false, false).await;
}

#[tokio::test]
async fn settlement_wait_exits_after_index_replacement() {
    waiting_loop_releases_stale_index(false, true).await;
}

async fn in_progress_wait_stops_after_index_change(replace: bool) {
    let (service, state, loops) = loop_room(30);
    let common = state.lock().unwrap().base.clone();
    let identity = LoopIdentity {
        key: "room",
        state: &state,
        common: &common,
        loops: &loops,
    };
    let before = format!("{:?}", state.lock().unwrap());
    let wait = identity.sleep_or_stop(&service, Duration::from_secs(30));
    tokio::pin!(wait);
    // 真实轮询至第一个 100ms sleep，确保索引变化发生在等待已开始之后。
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(wait.as_mut(), &mut cx).is_pending());
    let replacement = Arc::new(std::sync::Mutex::new(ShenyangMahjongLoopState::new(
        common.clone(),
    )));
    if replace {
        loops
            .lock()
            .unwrap()
            .insert("room".into(), replacement.clone());
    } else {
        loops.lock().unwrap().remove("room");
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .expect("wait must cancel promptly")
    );
    assert_eq!(format!("{:?}", state.lock().unwrap()), before);
    assert!(!common.lock().unwrap().stop_requested());
    assert_eq!(
        loops
            .lock()
            .unwrap()
            .get("room")
            .is_some_and(|s| Arc::ptr_eq(s, &replacement)),
        replace
    );
}

#[tokio::test]
async fn in_progress_wait_stops_after_index_removal() {
    in_progress_wait_stops_after_index_change(false).await;
}

#[tokio::test]
async fn in_progress_wait_stops_after_index_replacement() {
    in_progress_wait_stops_after_index_change(true).await;
}

#[tokio::test]
async fn in_progress_wait_ignores_poisoned_old_state_after_room_replacement() {
    let (service, state, loops) = loop_room(30);
    let common = state.lock().unwrap().base.clone();
    let identity = LoopIdentity {
        key: "room",
        state: &state,
        common: &common,
        loops: &loops,
    };
    let wait = identity.sleep_or_stop(&service, Duration::from_secs(30));
    tokio::pin!(wait);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(wait.as_mut(), &mut cx).is_pending());
    let mut room = service.lock().await;
    let current = room.reset_room_common_state_for_new_game("room").unwrap();
    let replacement = Arc::new(std::sync::Mutex::new(ShenyangMahjongLoopState::new(
        current.clone(),
    )));
    room.set_room_game_state(
        "room",
        Box::new(crate::game_state::ShenyangMahjongGameState::from_loop_state(replacement.clone())),
    );
    loops
        .lock()
        .unwrap()
        .insert("room".into(), replacement.clone());
    drop(room);
    let before = format!("{:?}", replacement.lock().unwrap());
    assert!(
        std::panic::catch_unwind(|| {
            let _state = state.lock().unwrap();
            let _common = common.lock().unwrap();
            panic!("injected stale wait failure");
        })
        .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .expect("replaced room must cancel old wait")
    );
    assert!(state.is_poisoned());
    assert!(common.is_poisoned());
    assert!(!current.is_poisoned());
    assert!(!current.lock().unwrap().stop_requested());
    assert_eq!(format!("{:?}", replacement.lock().unwrap()), before);
    assert!(Arc::ptr_eq(&loops.lock().unwrap()["room"], &replacement));
    assert!(service.lock().await.room_exists("room"));
}

#[tokio::test]
async fn healthy_wait_finishes_and_observes_stop() {
    let (service, state, loops) = loop_room(1);
    let common = state.lock().unwrap().base.clone();
    let identity = LoopIdentity {
        key: "room",
        state: &state,
        common: &common,
        loops: &loops,
    };
    assert!(
        !identity
            .sleep_or_stop(&service, Duration::from_millis(1))
            .await
    );
    let wait = identity.sleep_or_stop(&service, Duration::from_secs(30));
    tokio::pin!(wait);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(wait.as_mut(), &mut cx).is_pending());
    state.lock().unwrap().request_stop();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .unwrap()
    );
}

struct CommonOnly(Arc<std::sync::Mutex<ws_common::CommonGameState>>);

impl ws_common::GameState for CommonOnly {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<ws_common::CommonGameState>> {
        self.0.clone()
    }
}

async fn in_progress_wait_checks_current_damage_before_pruned_index(poison_round: bool) {
    use futures_util::FutureExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let (service, state, loops) = loop_room(30);
    let common = state.lock().unwrap().base.clone();
    service
        .lock()
        .await
        .set_room_game_state("room", Box::new(CommonOnly(common.clone())));
    let identity = LoopIdentity {
        key: "room",
        state: &state,
        common: &common,
        loops: &loops,
    };
    let wait = identity.sleep_or_stop(&service, Duration::from_secs(30));
    tokio::pin!(wait);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(wait.as_mut(), &mut cx).is_pending());
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            if poison_round {
                let _state = state.lock().unwrap();
                panic!("injected current round damage during wait");
            } else {
                let _common = common.lock().unwrap();
                panic!("injected current common damage during wait");
            }
        }))
        .is_err()
    );
    loops.lock().unwrap().remove("room");
    let failure = tokio::time::timeout(
        Duration::from_secs(2),
        AssertUnwindSafe(wait).catch_unwind(),
    )
    .await
    .unwrap();
    assert!(
        failure.is_err(),
        "current damage must reach supervision, rather than exit normally on missing index"
    );
    assert!(state.is_poisoned());
    assert_eq!(common.is_poisoned(), !poison_round);
    assert!(!loops.is_poisoned());
    assert!(loops.lock().unwrap().is_empty());
    assert!(service.lock().await.room_exists("room"));
}

#[tokio::test]
async fn in_progress_wait_checks_current_common_damage_before_pruned_index() {
    in_progress_wait_checks_current_damage_before_pruned_index(false).await;
}

#[tokio::test]
async fn in_progress_wait_checks_current_round_damage_before_pruned_index() {
    in_progress_wait_checks_current_damage_before_pruned_index(true).await;
}

#[tokio::test]
async fn service_lock_contention_counts_toward_existing_wait() {
    use futures_util::poll;
    let (service, state, loops) = loop_room(1);
    let common = state.lock().unwrap().base.clone();
    let identity = LoopIdentity {
        key: "room",
        state: &state,
        common: &common,
        loops: &loops,
    };
    let work = identity.sleep_or_stop(&service, Duration::from_millis(200));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    let room = service.lock().await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(poll!(&mut work).is_pending());
    drop(room);
    assert!(
        !tokio::time::timeout(Duration::from_millis(50), work)
            .await
            .expect("expired Mahjong wait must not restart after room lock release")
    );
}
