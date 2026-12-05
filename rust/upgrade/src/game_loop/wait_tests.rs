use super::{tests::running, *};
use futures_util::poll;

async fn wait_exits_when_registry_changes(paused: bool, replace: bool) {
    let mut table = running(UpgradePhase::Settlement);
    table.configs.insert(KEY_SETTLEMENT_TIME.into(), 30);
    table.common.lock().unwrap().paused = paused;
    let state = table.state.clone();
    let common = table.common.clone();
    let service = table.service.clone();
    let states = table.states.clone();
    let key = table.key.clone();
    {
        let mut state = state.lock().unwrap();
        state.hands = HashMap::from([
            (0, vec![1, 2, 3]),
            (1, vec![14]),
            (2, vec![27]),
            (3, vec![40]),
        ]);
        state.set_turn_countdown(9);
    }
    let before = serde_json::to_value(state.lock().unwrap().snapshot()).unwrap();
    let hands = state.lock().unwrap().hands.clone();
    let replacement = Arc::new(std::sync::Mutex::new(state.lock().unwrap().clone()));
    let (sender, mut messages, _disconnected) = ws_common::session_sender_channel(16);
    table.senders.lock().await.insert(1, sender);
    let work = table.run();
    tokio::pin!(work);
    // 已通过 step 的身份校验并进入结算 sleep，随后才改变索引。
    assert!(poll!(&mut work).is_pending());
    if replace {
        states
            .lock()
            .unwrap()
            .insert(key.clone(), replacement.clone());
    } else {
        states.lock().unwrap().remove(&key);
    }
    tokio::time::timeout(Duration::from_secs(1), &mut work)
        .await
        .expect("stale settlement wait must stop without waiting for old settlement timeout");
    assert_eq!(
        serde_json::to_value(state.lock().unwrap().snapshot()).unwrap(),
        before
    );
    assert_eq!(state.lock().unwrap().hands, hands);
    assert_eq!(common.lock().unwrap().turn_countdown, 9);
    assert!(!common.lock().unwrap().stop_requested());
    assert!(messages.try_recv().is_err());
    assert_eq!(
        states
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|s| Arc::ptr_eq(s, &replacement)),
        replace
    );
    let room = service.lock().await;
    assert!(room.room_exists(&key));
    assert!(Arc::ptr_eq(&room.room_common_state(&key).unwrap(), &common));
}

#[tokio::test]
async fn settlement_wait_exits_after_registry_removal() {
    wait_exits_when_registry_changes(false, false).await;
}

#[tokio::test]
async fn settlement_wait_exits_after_registry_replacement() {
    wait_exits_when_registry_changes(false, true).await;
}

#[tokio::test]
async fn paused_wait_exits_after_registry_removal() {
    wait_exits_when_registry_changes(true, false).await;
}

#[tokio::test]
async fn paused_wait_exits_after_registry_replacement() {
    wait_exits_when_registry_changes(true, true).await;
}

struct CommonOnly(Arc<std::sync::Mutex<ws_common::CommonGameState>>);

impl ws_common::GameState for CommonOnly {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<ws_common::CommonGameState>> {
        self.0.clone()
    }
}

#[tokio::test]
async fn in_progress_wait_ignores_poisoned_old_state_after_room_replacement() {
    let table = running(UpgradePhase::Settlement);
    let work = table.sleep_or_stop(Duration::from_secs(30));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    let mut room = table.service.lock().await;
    let current = room
        .reset_room_common_state_for_new_game(&table.key)
        .unwrap();
    let mut new_state = table.state.lock().unwrap().clone();
    new_state.base = current.clone();
    let replacement = Arc::new(std::sync::Mutex::new(new_state));
    room.set_room_game_state(&table.key, Box::new(CommonOnly(current.clone())));
    table
        .states
        .lock()
        .unwrap()
        .insert(table.key.clone(), replacement.clone());
    drop(room);
    let before = serde_json::to_value(replacement.lock().unwrap().snapshot()).unwrap();
    assert!(
        std::panic::catch_unwind(|| {
            let _state = table.state.lock().unwrap();
            let _common = table.common.lock().unwrap();
            panic!("injected stale wait damage");
        })
        .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), work)
            .await
            .unwrap()
    );
    assert!(table.state.is_poisoned());
    assert!(table.common.is_poisoned());
    assert!(!current.is_poisoned());
    assert!(!current.lock().unwrap().stop_requested());
    assert_eq!(
        serde_json::to_value(replacement.lock().unwrap().snapshot()).unwrap(),
        before
    );
    assert!(Arc::ptr_eq(
        &table.states.lock().unwrap()[&table.key],
        &replacement
    ));
    assert!(table.service.lock().await.room_exists(&table.key));
}

async fn current_wait_damage_reaches_supervision(poison_round: bool) {
    use futures_util::FutureExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let table = running(UpgradePhase::Settlement);
    table
        .service
        .lock()
        .await
        .set_room_game_state(&table.key, Box::new(CommonOnly(table.common.clone())));
    let work = table.sleep_or_stop(Duration::from_secs(30));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            if poison_round {
                let _state = table.state.lock().unwrap();
                panic!("injected current round damage");
            } else {
                let _common = table.common.lock().unwrap();
                panic!("injected current common damage");
            }
        }))
        .is_err()
    );
    table.states.lock().unwrap().remove(&table.key);
    let failure = tokio::time::timeout(
        Duration::from_secs(1),
        AssertUnwindSafe(work).catch_unwind(),
    )
    .await
    .unwrap();
    assert!(
        failure.is_err(),
        "current damage must not become a normal exit after index removal"
    );
    assert!(table.state.is_poisoned());
    assert_eq!(table.common.is_poisoned(), !poison_round);
    assert!(!table.states.is_poisoned());
    assert!(table.states.lock().unwrap().is_empty());
    assert!(table.service.lock().await.room_exists(&table.key));
}

#[tokio::test]
async fn wait_checks_current_common_damage_before_pruned_index() {
    current_wait_damage_reaches_supervision(false).await;
}

#[tokio::test]
async fn wait_checks_current_round_damage_before_pruned_index() {
    current_wait_damage_reaches_supervision(true).await;
}

#[tokio::test]
async fn healthy_wait_finishes_and_observes_stop() {
    let table = running(UpgradePhase::Settlement);
    assert!(!table.sleep_or_stop(Duration::ZERO).await);
    assert!(!table.sleep_or_stop(Duration::from_millis(1)).await);
    let work = table.sleep_or_stop(Duration::from_secs(30));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    table.common.lock().unwrap().request_stop();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), work)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn service_lock_contention_counts_toward_existing_wait() {
    let table = running(UpgradePhase::Settlement);
    let work = table.sleep_or_stop(Duration::from_millis(200));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    let room = table.service.lock().await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(poll!(&mut work).is_pending());
    drop(room);
    assert!(
        !tokio::time::timeout(Duration::from_millis(50), work)
            .await
            .expect("expired wait must not restart after the room lock becomes available")
    );
}
