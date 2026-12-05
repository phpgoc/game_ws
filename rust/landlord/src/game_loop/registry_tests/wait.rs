use super::*;

async fn settlement_wait_exits_after_registry_change(replace: bool) {
    let (service, state, states) = super::super::coverage_tests::loop_room();
    prepare_phase(PhaseCase::Settlement, &state);
    let identity = LoopIdentity::new("room", &state, &states);
    let common = state.lock().unwrap().base.clone();
    let replacement = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(
        common.clone(),
    )));
    let before = facts(&state);
    let replacement_before = facts(&replacement);
    let (sender, mut messages, _) = session_sender_channel(16);
    let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let configs = HashMap::from([("settlement_time".into(), 30)]);
    let pending = handle_settlement_phase("room", &state, &configs, &service, &senders, &identity);
    tokio::pin!(pending);
    assert!(poll!(&mut pending).is_pending());
    if replace {
        states
            .lock()
            .unwrap()
            .insert("room".into(), replacement.clone());
    } else {
        states.lock().unwrap().remove("room");
    }
    assert!(
        timeout(Duration::from_secs(1), &mut pending)
            .await
            .expect("stale landlord settlement wait must exit without waiting for old timeout")
    );
    assert_eq!(facts(&state), before);
    assert_eq!(facts(&replacement), replacement_before);
    assert!(messages.try_recv().is_err());
    assert!(!common.lock().unwrap().stop_requested());
    assert_eq!(
        states
            .lock()
            .unwrap()
            .get("room")
            .is_some_and(|s| Arc::ptr_eq(s, &replacement)),
        replace
    );
    assert!(Arc::ptr_eq(
        &service.lock().await.room_common_state("room").unwrap(),
        &common
    ));
}

#[tokio::test]
async fn settlement_wait_exits_after_registry_removal() {
    settlement_wait_exits_after_registry_change(false).await;
}

#[tokio::test]
async fn settlement_wait_exits_after_registry_replacement() {
    settlement_wait_exits_after_registry_change(true).await;
}

#[tokio::test]
async fn in_progress_wait_ignores_poisoned_old_state_after_room_replacement() {
    let (service, state, states) = super::super::coverage_tests::loop_room();
    let identity = LoopIdentity::new("room", &state, &states);
    let common = state.lock().unwrap().base.clone();
    let work = identity.sleep_or_stop(&service, Duration::from_secs(30));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    let mut room = service.lock().await;
    let current = room.reset_room_common_state_for_new_game("room").unwrap();
    let replacement = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(
        current.clone(),
    )));
    room.set_room_game_state(
        "room",
        Box::new(crate::game_state::LandlordGameState::from_loop_state(
            replacement.clone(),
        )),
    );
    states
        .lock()
        .unwrap()
        .insert("room".into(), replacement.clone());
    drop(room);
    let before = facts(&replacement);
    assert!(
        std::panic::catch_unwind(|| {
            let _state = state.lock().unwrap();
            let _common = common.lock().unwrap();
            panic!("injected stale landlord wait damage");
        })
        .is_err()
    );
    assert!(timeout(Duration::from_secs(1), work).await.unwrap());
    assert!(state.is_poisoned());
    assert!(common.is_poisoned());
    assert!(!current.is_poisoned());
    assert!(!current.lock().unwrap().stop_requested());
    assert_eq!(facts(&replacement), before);
    assert!(Arc::ptr_eq(&states.lock().unwrap()["room"], &replacement));
    assert!(service.lock().await.room_exists("room"));
}

struct CommonOnly(Arc<std::sync::Mutex<ws_common::CommonGameState>>);
impl ws_common::GameState for CommonOnly {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<ws_common::CommonGameState>> {
        self.0.clone()
    }
}

async fn current_wait_damage_reaches_supervision(poison_round: bool) {
    use futures_util::FutureExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let (service, state, states) = super::super::coverage_tests::loop_room();
    let identity = LoopIdentity::new("room", &state, &states);
    let common = state.lock().unwrap().base.clone();
    service
        .lock()
        .await
        .set_room_game_state("room", Box::new(CommonOnly(common.clone())));
    let work = identity.sleep_or_stop(&service, Duration::from_secs(30));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            if poison_round {
                let _state = state.lock().unwrap();
                panic!("injected current landlord round damage");
            } else {
                let _common = common.lock().unwrap();
                panic!("injected current landlord common damage");
            }
        }))
        .is_err()
    );
    states.lock().unwrap().remove("room");
    let failure = timeout(
        Duration::from_secs(1),
        AssertUnwindSafe(work).catch_unwind(),
    )
    .await
    .unwrap();
    assert!(
        failure.is_err(),
        "damaged current loop must reach supervision despite removed index"
    );
    assert!(state.is_poisoned());
    assert_eq!(common.is_poisoned(), !poison_round);
    assert!(!states.is_poisoned());
    assert!(states.lock().unwrap().is_empty());
    assert!(service.lock().await.room_exists("room"));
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
    let (service, state, states) = super::super::coverage_tests::loop_room();
    let identity = LoopIdentity::new("room", &state, &states);
    assert!(
        !identity
            .sleep_or_stop(&service, Duration::from_millis(1))
            .await
    );
    let work = identity.sleep_or_stop(&service, Duration::from_secs(30));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    state.lock().unwrap().request_stop();
    assert!(timeout(Duration::from_secs(1), work).await.unwrap());
}

#[tokio::test]
async fn service_lock_contention_counts_toward_existing_wait() {
    let (service, state, states) = super::super::coverage_tests::loop_room();
    let identity = LoopIdentity::new("room", &state, &states);
    let work = identity.sleep_or_stop(&service, Duration::from_millis(200));
    tokio::pin!(work);
    assert!(poll!(&mut work).is_pending());
    let room = service.lock().await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(poll!(&mut work).is_pending());
    drop(room);
    assert!(
        !timeout(Duration::from_millis(50), work)
            .await
            .expect("expired landlord wait must not restart after room lock release")
    );
}
