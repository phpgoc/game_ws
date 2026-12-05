use super::coverage_tests::loop_room;
use super::*;
use std::task::Poll;

#[derive(Clone, Copy, Debug)]
enum Case {
    Start,
    NextCaller,
    Landlord,
    AllPass,
}

fn prepare(case: Case, state: &Arc<std::sync::Mutex<LandlordLoopState>>) {
    let mut game = state.lock().unwrap();
    if matches!(case, Case::Start) {
        return;
    }
    game.generate_card_with_seed(704_101);
    game.phase = LandlordPhase::CallLandlord;
    game.call_position = 0;
    game.current_position = 0;
    game.score = 1;
    game.call_history = vec![(0, 1)];
    match case {
        Case::Landlord => {
            game.score = 3;
            game.call_history = vec![(0, 3)];
        }
        Case::AllPass => {
            game.current_position = 2;
            game.score = 0;
            game.call_history = vec![(0, 0), (1, 0), (2, 0)];
        }
        _ => {}
    }
    game.set_action_received(true);
}

async fn advance(
    case: Case,
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
    room: &Arc<Mutex<RoomService>>,
    senders: &SessionSenders,
    common: &LoopIdentity,
) {
    if matches!(case, Case::Start) {
        let _ = handle_start_phase(
            "room",
            state,
            &[0, 1, 2],
            room,
            senders,
            &HashMap::new(),
            common,
        )
        .await;
    } else {
        handle_call_landlord_phase(
            "room",
            state,
            &[0, 1, 2],
            &HashMap::new(),
            room,
            senders,
            common,
        )
        .await;
    }
}

fn facts(state: &Arc<std::sync::Mutex<LandlordLoopState>>) -> serde_json::Value {
    let game = state.lock().unwrap();
    serde_json::json!({
        "phase": game.phase as i32,
        "round": game.settlement_round,
        "position": game.current_position,
        "caller": game.call_position,
        "score": game.score,
        "hands": &game.hands,
        "hidden": &game.hidden_cards,
        "landlord": game.landlord_position,
        "calls": &game.call_history,
        "countdown": game.turn_countdown(),
        "action_received": game.action_received(),
    })
}

async fn ordered(case: Case) {
    let (room, state, states) = loop_room();
    prepare(case, &state);
    let common = LoopIdentity::new("room", &state, &states);
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let sending = senders.lock().await;
    let action = {
        let (room, state, senders, common) =
            (room.clone(), state.clone(), senders.clone(), common.clone());
        tokio::spawn(async move { advance(case, &state, &room, &senders, &common).await })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let changed = {
                let game = state.lock().unwrap();
                match case {
                    Case::Start => game.hands.len() == 3,
                    Case::NextCaller => game.current_position == 1,
                    Case::Landlord => game.phase == LandlordPhase::Play,
                    Case::AllPass => game.phase == LandlordPhase::Start,
                }
            };
            if changed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("phase transition");
    assert!(state.try_lock().is_ok(), "game lock held while queuing");
    assert!(
        state.lock().unwrap().base.try_lock().is_ok(),
        "common lock held while queuing"
    );
    let locked = tokio::time::timeout(Duration::from_millis(40), room.lock())
        .await
        .is_err();
    drop(sending);
    tokio::time::timeout(Duration::from_secs(2), action)
        .await
        .unwrap()
        .unwrap();
    let mut events = Vec::new();
    while let Ok(frame) = messages.try_recv() {
        events.push(serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap());
    }
    let codes = events
        .iter()
        .map(|event| event["code"].as_i64().unwrap())
        .collect::<Vec<_>>();
    let expected_codes = match case {
        Case::Start => vec![WsCode::DEAL, WsCode::CHANGE_PHASE, WsCode::CHANGE_DEAL],
        Case::NextCaller => vec![WsCode::CHANGE_DEAL],
        Case::Landlord => vec![
            WsCode::CHANGE_PHASE,
            WsCode::DEAL_OPEN_CARDS,
            WsCode::CHANGE_DEAL,
        ],
        Case::AllPass => vec![WsCode::CHANGE_PHASE, WsCode::CHANGE_DEAL],
    };
    assert_eq!(
        codes,
        expected_codes
            .iter()
            .map(|code| *code as i64)
            .collect::<Vec<_>>()
    );
    let game = state.lock().unwrap();
    match case {
        Case::Start => {
            assert_eq!(game.phase, LandlordPhase::CallLandlord);
            assert_eq!(
                events[0]["data"]["cards"],
                serde_json::json!(game.hands[&0])
            );
            let mut cards = game
                .hands
                .values()
                .flatten()
                .copied()
                .chain(game.hidden_cards.iter().copied())
                .collect::<Vec<_>>();
            cards.sort_unstable();
            assert_eq!(cards, (1..=54).collect::<Vec<_>>());
            assert!(game.hands.values().all(|hand| hand.len() == 17));
        }
        Case::Landlord => {
            assert_eq!(game.landlord_position, Some(0));
            assert_eq!(game.hands[&0].len(), 20);
            assert_eq!(
                events[1]["data"]["cards"],
                serde_json::json!(game.hidden_cards)
            );
        }
        Case::AllPass => assert_eq!(game.call_position, 1),
        Case::NextCaller => assert_eq!(game.current_position, 1),
    }
    let last = events.last().unwrap();
    assert_eq!(last["data"]["position"], game.current_position);
    assert_eq!(last["data"]["turn_countdown"], game.turn_countdown());
    assert!(
        locked,
        "{case:?}: state and outbound phase events must commit under one service lock"
    );
}

#[tokio::test]
async fn initial_deal_and_call_phase_are_ordered() {
    ordered(Case::Start).await;
}

#[tokio::test]
async fn next_caller_is_ordered() {
    ordered(Case::NextCaller).await;
}

#[tokio::test]
async fn landlord_assignment_is_ordered() {
    ordered(Case::Landlord).await;
}

#[tokio::test]
async fn all_pass_redeal_is_ordered() {
    ordered(Case::AllPass).await;
}

async fn waits_for_service(case: Case) {
    let (room, state, states) = loop_room();
    prepare(case, &state);
    let common = LoopIdentity::new("room", &state, &states);
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let holding = room.lock().await;
    let before = facts(&state);
    let action = advance(case, &state, &room, &senders, &common);
    tokio::pin!(action);
    assert!(matches!(
        futures_util::poll!(action.as_mut()),
        Poll::Pending
    ));
    assert_eq!(
        facts(&state),
        before,
        "{case:?}: state changed before obtaining service lock"
    );
    drop(holding);
    action.await;
}

#[tokio::test]
async fn initial_deal_waits_for_service_before_mutating() {
    waits_for_service(Case::Start).await;
}

#[tokio::test]
async fn call_transition_waits_for_service_before_mutating() {
    waits_for_service(Case::Landlord).await;
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Pause,
    Stop,
    Replace,
    Phase,
    NoAction,
}

async fn rechecks_after_wait(case: Case) {
    for change in [
        Change::Pause,
        Change::Stop,
        Change::Replace,
        Change::Phase,
        Change::NoAction,
    ] {
        if matches!((case, change), (Case::Start, Change::NoAction)) {
            continue;
        }
        let (room, state, states) = loop_room();
        prepare(case, &state);
        let common = LoopIdentity::new("room", &state, &states);
        let (sender, mut messages, _) = ws_common::session_sender_channel(16);
        let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
        let mut holding = room.lock().await;
        let action = advance(case, &state, &room, &senders, &common);
        tokio::pin!(action);
        assert!(matches!(
            futures_util::poll!(action.as_mut()),
            Poll::Pending
        ));
        let mut replacement = None;
        match change {
            Change::Pause => {
                state.lock().unwrap().base.lock().unwrap().pause();
            }
            Change::Stop => {
                state.lock().unwrap().base.lock().unwrap().request_stop();
            }
            Change::Replace => {
                replacement = holding.reset_room_common_state_for_new_game("room");
            }
            Change::Phase => {
                state.lock().unwrap().phase = LandlordPhase::Settlement;
            }
            Change::NoAction => {
                state.lock().unwrap().set_action_received(false);
            }
        }
        let before = facts(&state);
        drop(holding);
        action.await;
        assert_eq!(facts(&state), before, "{case:?}, {change:?}");
        assert!(
            matches!(
                messages.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "{case:?}, {change:?}: stale events queued"
        );
        if let Some(replacement) = replacement {
            assert!(Arc::ptr_eq(
                &room.lock().await.room_common_state("room").unwrap(),
                &replacement
            ));
        }
    }
}

#[tokio::test]
async fn initial_deal_rechecks_lifecycle_after_service_wait() {
    rechecks_after_wait(Case::Start).await;
}

#[tokio::test]
async fn call_transition_rechecks_lifecycle_after_service_wait() {
    rechecks_after_wait(Case::Landlord).await;
}
