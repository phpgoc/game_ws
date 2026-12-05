use super::*;
use futures_util::poll;
use tokio::time::timeout;
use ws_common::session_sender_channel;

const DEADLINE: Duration = Duration::from_secs(3);

fn facts(state: &Arc<std::sync::Mutex<LandlordLoopState>>) -> serde_json::Value {
    let state = state.lock().unwrap();
    let base = state.base.lock().unwrap();
    serde_json::json!({
        "phase": state.phase as i32, "round": state.settlement_round,
        "position": state.current_position, "hands": state.hands,
        "hidden": state.hidden_cards, "calls": state.call_history,
        "history": state.play_history.iter().map(|record| (record.position, &record.cards, &record.benchmark)).collect::<Vec<_>>(),
        "scores": state.player_scores, "landlord": state.landlord_position,
        "last": state.last_play, "pending": state.current_play,
        "action": base.action_received, "countdown": base.turn_countdown,
        "away": base.away_positions, "takeover": base.ai_takeover_positions,
        "stopped": base.stop_requested(),
    })
}

#[tokio::test]
async fn removed_registry_cannot_start_dealing_or_clear_the_live_room() {
    let (service, state, states) = super::coverage_tests::loop_room();
    let common = state.lock().unwrap().base.clone();
    let before = facts(&state);
    let (sender, mut messages, _) = session_sender_channel(32);
    let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let guard = service.lock().await.game_loop_guard("room").unwrap();
    let holding = service.lock().await;
    states.lock().unwrap().remove("room");
    start_game_loop(
        "room".into(),
        state.clone(),
        service.clone(),
        senders,
        states.clone(),
        guard,
    );
    drop(holding);
    let exited = timeout(DEADLINE, async {
        while Arc::strong_count(&state) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let after = facts(&state);
    let has_messages = messages.try_recv().is_ok();
    let current = service.lock().await.room_common_state("room").unwrap();
    state.lock().unwrap().request_stop();
    assert!(
        exited,
        "unregistered loop must release its state without a stop request"
    );
    assert_eq!(
        after, before,
        "unregistered background must not deal or change the live room"
    );
    assert!(!has_messages);
    assert!(Arc::ptr_eq(&current, &common));
}

#[derive(Clone, Copy, Debug)]
enum PhaseCase {
    Start,
    Call,
    Play,
    Settlement,
}

async fn advance(
    case: PhaseCase,
    service: &Arc<Mutex<RoomService>>,
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
    senders: &SessionSenders,
    identity: &LoopIdentity,
) {
    match case {
        PhaseCase::Start => {
            handle_start_phase(
                "room",
                state,
                &[0, 1, 2],
                service,
                senders,
                &HashMap::new(),
                identity,
            )
            .await;
        }
        PhaseCase::Call => {
            handle_call_landlord_phase(
                "room",
                state,
                &[0, 1, 2],
                &HashMap::new(),
                service,
                senders,
                identity,
            )
            .await
        }
        PhaseCase::Play => {
            handle_play_phase(
                state,
                &[0, 1, 2],
                &HashMap::new(),
                "room",
                service,
                senders,
                identity,
            )
            .await;
        }
        PhaseCase::Settlement => {
            handle_settlement_phase(
                "room",
                state,
                &HashMap::from([("settlement_time".into(), 0)]),
                service,
                senders,
                identity,
            )
            .await;
        }
    }
}

fn prepare_phase(case: PhaseCase, state: &Arc<std::sync::Mutex<LandlordLoopState>>) {
    let mut state = state.lock().unwrap();
    if matches!(case, PhaseCase::Start) {
        return;
    }
    state.generate_card_with_seed(709_202);
    state.current_position = 0;
    state.phase = match case {
        PhaseCase::Call => LandlordPhase::CallLandlord,
        PhaseCase::Play => LandlordPhase::Play,
        PhaseCase::Settlement => LandlordPhase::Settlement,
        PhaseCase::Start => unreachable!(),
    };
    state.landlord_position = Some(0);
    state.set_action_received(true);
    if matches!(case, PhaseCase::Call) {
        state.score = 3;
        state.call_history = vec![(0, 3)];
    }
    if matches!(case, PhaseCase::Play) {
        state.current_play = vec![state.hands[&0][0]];
    }
}

#[tokio::test]
async fn removed_or_replaced_registry_cannot_commit_any_phase_after_service_wait() {
    for case in [
        PhaseCase::Start,
        PhaseCase::Call,
        PhaseCase::Play,
        PhaseCase::Settlement,
    ] {
        for replace in [false, true] {
            let (service, state, states) = super::coverage_tests::loop_room();
            prepare_phase(case, &state);
            let common = state.lock().unwrap().base.clone();
            let identity = LoopIdentity::new("room", &state, &states);
            let replacement = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(
                common.clone(),
            )));
            let replacement_before = facts(&replacement);
            let before = facts(&state);
            let (sender, mut messages, _) = session_sender_channel(32);
            let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
            let holding = service.lock().await;
            let pending = advance(case, &service, &state, &senders, &identity);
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
            drop(holding);
            timeout(DEADLINE, &mut pending).await.unwrap();
            assert_eq!(facts(&state), before, "{case:?}, replace={replace}");
            assert_eq!(facts(&replacement), replacement_before);
            assert!(messages.try_recv().is_err());
            if replace {
                assert!(Arc::ptr_eq(&states.lock().unwrap()["room"], &replacement));
            }
        }
    }
}

#[tokio::test]
async fn removed_registry_cannot_tick_or_promote_at_either_automatic_boundary() {
    for prepare in [false, true] {
        for seconds in [0, 9] {
            let (service, state, states) = super::coverage_tests::loop_room();
            service.lock().await.set_session_active_membership(1, true);
            {
                let mut state = state.lock().unwrap();
                state.generate_card_with_seed(709_203);
                state.phase = LandlordPhase::CallLandlord;
                state.set_turn_countdown(seconds);
            }
            let identity = LoopIdentity::new("room", &state, &states);
            let (sender, mut messages, _) = session_sender_channel(32);
            let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
            let context = AutomaticContext::new("room", &state, &service, &senders, &identity);
            let mut turn = WaitingTurn::capture(&state);
            let before = facts(&state);
            let holding = service.lock().await;
            let pending = async {
                if prepare {
                    context.prepare(&mut turn).await
                } else {
                    context.commit(turn, None).await
                }
            };
            tokio::pin!(pending);
            assert!(poll!(&mut pending).is_pending());
            states.lock().unwrap().remove("room");
            drop(holding);
            assert_eq!(
                timeout(DEADLINE, &mut pending).await.unwrap(),
                AutomaticStep::Stop
            );
            assert_eq!(facts(&state), before);
            assert!(messages.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn replaced_registry_cleanup_preserves_the_live_room_and_new_index() {
    let (service, state, states) = super::coverage_tests::loop_room();
    let identity = LoopIdentity::new("room", &state, &states);
    let common = state.lock().unwrap().base.clone();
    let replacement = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(
        common.clone(),
    )));
    let before = facts(&replacement);
    states
        .lock()
        .unwrap()
        .insert("room".into(), replacement.clone());
    identity.cleanup(&service).await;
    assert!(Arc::ptr_eq(&states.lock().unwrap()["room"], &replacement));
    assert!(Arc::ptr_eq(
        &service.lock().await.room_common_state("room").unwrap(),
        &common
    ));
    assert_eq!(facts(&replacement), before);
}

#[tokio::test]
async fn replaced_common_still_removes_the_old_registry_entry() {
    let (service, state, states) = super::coverage_tests::loop_room();
    let identity = LoopIdentity::new("room", &state, &states);
    let before = facts(&state);
    let replacement = service
        .lock()
        .await
        .reset_room_common_state_for_new_game("room")
        .unwrap();
    identity.cleanup(&service).await;
    assert!(!states.lock().unwrap().contains_key("room"));
    assert!(Arc::ptr_eq(
        &service.lock().await.room_common_state("room").unwrap(),
        &replacement
    ));
    assert_eq!(facts(&state), before);
}

#[cfg(feature = "official")]
#[path = "registry_tests/calculation.rs"]
mod calculation;

#[path = "registry_tests/failure.rs"]
mod failure;

#[tokio::test]
async fn removed_registry_cannot_consume_the_waiting_countdown() {
    let (service, state, states) = super::coverage_tests::loop_room();
    let common = state.lock().unwrap().base.clone();
    {
        let mut state = state.lock().unwrap();
        state.generate_card_with_seed(709_201);
        state.phase = LandlordPhase::CallLandlord;
        state.set_turn_countdown(9);
    }
    let before = facts(&state);
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let guard = service.lock().await.game_loop_guard("room").unwrap();
    states.lock().unwrap().remove("room");
    start_game_loop(
        "room".into(),
        state.clone(),
        service.clone(),
        senders,
        states.clone(),
        guard,
    );
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    let after = facts(&state);
    let current = service.lock().await.room_common_state("room").unwrap();
    common.lock().unwrap().request_stop();
    assert_eq!(
        after, before,
        "unregistered background must not spend the countdown"
    );
    assert!(Arc::ptr_eq(&current, &common));
}

#[path = "registry_tests/wait.rs"]
mod wait;
