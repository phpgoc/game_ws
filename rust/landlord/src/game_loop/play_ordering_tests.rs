use super::coverage_tests::loop_room;
use super::*;
use std::task::Poll;

#[derive(Clone, Copy, Debug)]
enum Case {
    Play,
    Pass,
    Win,
    NextRound,
}

fn prepare(case: Case, state: &Arc<std::sync::Mutex<LandlordLoopState>>) {
    let mut game = state.lock().unwrap();
    game.phase = LandlordPhase::Play;
    game.landlord_position = Some(0);
    game.current_position = 0;
    game.score = 2;
    game.settlement_round = 1;
    game.hands = HashMap::from([(0, vec![1, 2]), (1, vec![3, 4]), (2, vec![5, 6])]);
    game.hidden_cards = vec![7, 8, 9];
    game.current_play = vec![1];
    game.set_action_received(true);
    match case {
        Case::Pass => {
            game.current_position = 1;
            game.last_play_position = 0;
            game.last_play = vec![1];
            game.hands.insert(0, vec![2]);
            game.current_play.clear();
            game.play_history.push(LandlordPlayRecord {
                position: 0,
                cards: vec![1],
                benchmark: vec![],
            });
        }
        Case::Win => {
            game.hands.insert(0, vec![1, 14, 27, 40]);
            game.current_play = vec![1, 14, 27, 40];
        }
        Case::NextRound => {
            game.phase = LandlordPhase::Settlement;
            game.current_play.clear();
            game.player_scores = HashMap::from([(0, 16), (1, -8), (2, -8)]);
            game.set_action_received(false);
        }
        Case::Play => {}
    }
}

async fn advance(
    case: Case,
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
    room: &Arc<Mutex<RoomService>>,
    senders: &SessionSenders,
    common: &LoopIdentity,
) {
    if matches!(case, Case::NextRound) {
        let _ = handle_settlement_phase(
            "room",
            state,
            &HashMap::from([("settlement_time".into(), 0)]),
            room,
            senders,
            common,
        )
        .await;
    } else {
        let _ = handle_play_phase(
            state,
            &[0, 1, 2],
            &HashMap::new(),
            "room",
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
        "scores": &game.player_scores,
        "hands": &game.hands,
        "hidden": &game.hidden_cards,
        "landlord": game.landlord_position,
        "last": &game.last_play,
        "last_position": game.last_play_position,
        "pending": &game.current_play,
        "history": game.play_history.iter().map(|record| (record.position, &record.cards, &record.benchmark)).collect::<Vec<_>>(),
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
                    Case::Play => game.hands[&0] == [2],
                    Case::Pass => game.current_position == 2,
                    Case::Win => game.player_scores.get(&0) == Some(&16),
                    Case::NextRound => game.phase == LandlordPhase::Start,
                }
            };
            if changed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("play transition");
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
    let expected = match case {
        Case::Play | Case::Pass => vec![WsCode::CHANGE_DEAL],
        Case::Win => vec![
            WsCode::CHANGE_PHASE,
            WsCode::SHOW_HIDDEN_CARDS,
            WsCode::DEAL_OPEN_CARDS,
            WsCode::DEAL_OPEN_CARDS,
            WsCode::DEAL_OPEN_CARDS,
            WsCode::GAME_OVER,
        ],
        Case::NextRound => vec![WsCode::CHANGE_PHASE],
    };
    assert_eq!(
        codes,
        expected.iter().map(|code| *code as i64).collect::<Vec<_>>()
    );
    let game = state.lock().unwrap();
    for event in &events {
        if event["code"] == WsCode::CHANGE_PHASE as i32 {
            assert_eq!(event["data"]["phase"], game.phase as i32);
            assert_eq!(event["data"]["position"], game.current_position);
        }
    }
    match case {
        Case::Win => {
            let over: WsLandlordGameOverEvent =
                serde_json::from_value(events.last().unwrap()["data"].clone()).unwrap();
            assert!(over.is_landlord);
            assert!(over.spring);
            assert_eq!(over.round_score, 8);
            assert_eq!(over.bomb_count, 1);
            assert_eq!(over.multiplier, 4);
            assert_eq!(
                over.player_scores,
                HashMap::from([(0, 16), (1, -8), (2, -8)])
            );
            assert_eq!(
                events[1]["data"]["cards"],
                serde_json::json!(game.hidden_cards)
            );
            for (event, position) in events[2..5].iter().zip(0..3) {
                assert_eq!(
                    event["data"]["cards"],
                    serde_json::json!(game.hands[&position])
                );
            }
        }
        Case::NextRound => {
            assert_eq!(game.call_position, 1);
            assert!(game.hands.is_empty());
            assert_eq!(
                game.player_scores,
                HashMap::from([(0, 16), (1, -8), (2, -8)])
            );
        }
        Case::Play | Case::Pass => {
            assert_eq!(events[0]["data"]["position"], game.current_position);
            assert_eq!(events[0]["data"]["turn_countdown"], game.turn_countdown());
            assert!(!game.action_received());
            if matches!(case, Case::Pass) {
                assert_eq!(game.play_history.last().unwrap().benchmark, vec![1]);
                assert!(game.play_history.last().unwrap().cards.is_empty());
            }
        }
    }
    assert!(
        locked,
        "{case:?}: play state and messages must commit under one service lock"
    );
}

#[tokio::test]
async fn accepted_play_is_ordered() {
    ordered(Case::Play).await;
}
#[tokio::test]
async fn accepted_pass_is_ordered() {
    ordered(Case::Pass).await;
}
#[tokio::test]
async fn game_over_and_scores_are_ordered() {
    ordered(Case::Win).await;
}
#[tokio::test]
async fn settlement_redeal_is_ordered() {
    ordered(Case::NextRound).await;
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
        "{case:?}: state changed before service lock"
    );
    drop(holding);
    action.await;
}

#[tokio::test]
async fn play_waits_for_service_before_mutating() {
    waits_for_service(Case::Win).await;
}
#[tokio::test]
async fn settlement_waits_for_service_before_mutating() {
    waits_for_service(Case::NextRound).await;
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Pause,
    Stop,
    Replace,
    Phase,
    NoAction,
}

async fn rechecks(case: Case) {
    for change in [
        Change::Pause,
        Change::Stop,
        Change::Replace,
        Change::Phase,
        Change::NoAction,
    ] {
        if matches!((case, change), (Case::NextRound, Change::NoAction)) {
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
                state.lock().unwrap().phase = LandlordPhase::CallLandlord;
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
async fn play_rechecks_lifecycle_after_service_wait() {
    rechecks(Case::Win).await;
}
#[tokio::test]
async fn settlement_rechecks_lifecycle_after_service_wait() {
    rechecks(Case::NextRound).await;
}

#[tokio::test]
async fn completed_play_is_consumed_once() {
    let (room, state, states) = loop_room();
    prepare(Case::Win, &state);
    let common = LoopIdentity::new("room", &state, &states);
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    advance(Case::Win, &state, &room, &senders, &common).await;
    while messages.try_recv().is_ok() {}
    let before = facts(&state);
    advance(Case::Win, &state, &room, &senders, &common).await;
    assert_eq!(facts(&state), before);
    assert!(matches!(
        messages.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn pause_during_settlement_delay_preserves_round_until_resumed() {
    let (room, state, states) = loop_room();
    prepare(Case::NextRound, &state);
    let common = LoopIdentity::new("room", &state, &states);
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let configs = HashMap::from([("settlement_time".into(), 1)]);
    let action = handle_settlement_phase("room", &state, &configs, &room, &senders, &common);
    tokio::pin!(action);
    assert!(matches!(
        futures_util::poll!(action.as_mut()),
        Poll::Pending
    ));
    state.lock().unwrap().base.lock().unwrap().pause();
    let before = facts(&state);
    assert!(!action.await);
    assert_eq!(facts(&state), before);
    assert!(matches!(
        messages.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    state.lock().unwrap().base.lock().unwrap().resume();
    advance(Case::NextRound, &state, &room, &senders, &common).await;
    assert_eq!(state.lock().unwrap().call_position, 1);
    assert_eq!(state.lock().unwrap().phase, LandlordPhase::Start);
}
