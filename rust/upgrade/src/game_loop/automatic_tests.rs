use super::super::coverage_tests::ROOM_KEY;
use super::{tests::running, *};
use crate::state::BuryPlan;
use share_type_public::{GameId, Routes, UpgradeSuit};
use tokio::sync::oneshot;
use upgrade_common::Suit;
use ws_common::{ClientRequest, session_sender_channel};

fn playing() -> Loop {
    let table = running(UpgradePhase::Play);
    table.state.lock().unwrap().hands =
        HashMap::from([(0, vec![1, 2]), (1, vec![14]), (2, vec![27]), (3, vec![40])]);
    {
        let mut base = table.common.lock().unwrap();
        base.set_member_position(0, true);
        base.mark_away(0);
        base.mark_ai_takeover_position(0);
        base.turn_countdown = 30;
    }
    table
}

fn burying() -> Loop {
    let table = running(UpgradePhase::Bury);
    {
        let mut state = table.state.lock().unwrap();
        state.hands.insert(0, vec![1, 2, 3]);
        state.round_index = 1;
        state.rules.trump_suit = None;
        state.rules.bottom_card_count = 2;
    }
    table.common.lock().unwrap().set_member_position(0, true);
    table
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn play_calculation_releases_all_live_locks_until_ordered_commit() {
    let table = Arc::new(playing());
    let (sender, mut receiver, _) = session_sender_channel(16);
    table.senders.lock().await.insert(1, sender);
    let (begun, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let step = tokio::spawn({
        let table = table.clone();
        async move {
            table
                .step_with_automatic(
                    automatic::Turn::capture(&table.state),
                    Arc::new(Semaphore::new(1)),
                    move |_, snapshot| {
                        begun
                            .send(snapshot.private_hand(snapshot.current_position))
                            .unwrap();
                        wait.blocking_recv().unwrap();
                        Some(automatic::Action::Play(vec![2]))
                    },
                )
                .await
        }
    });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap(),
        vec![1, 2]
    );
    let live_locks_released = tokio::time::timeout(Duration::from_secs(1), async {
        let _room = table.service.lock().await;
        table.state.try_lock().is_ok() && table.common.try_lock().is_ok()
    })
    .await
    .unwrap_or(false);
    // Block delivery after the state change to check the foreground ordering contract.
    let senders = table.senders.lock().await;
    release.send(()).unwrap();
    assert!(live_locks_released);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !table.state.lock().unwrap().play_history.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(table.service.try_lock().is_err());
    assert_eq!(table.state.lock().unwrap().hands[&0], vec![1]);
    assert!(receiver.try_recv().is_err());
    drop(senders);
    assert!(matches!(step.await.unwrap(), Step::Wait(_)));
    let play: serde_json::Value =
        serde_json::from_str(receiver.try_recv().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(play["code"], WsCode::PLAY as i32);
    assert_eq!(play["data"]["cards"], serde_json::json!([2]));
    let snapshot: serde_json::Value =
        serde_json::from_str(receiver.try_recv().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(snapshot["code"], WsCode::TABLE_SNAPSHOT as i32);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn taking_control_back_abandons_the_old_play_even_if_the_worker_keeps_running() {
    let table = Arc::new(playing());
    let (sender, mut receiver, _) = session_sender_channel(16);
    table.senders.lock().await.insert(1, sender);
    let slots = Arc::new(Semaphore::new(1));
    let (begun, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let step = tokio::spawn({
        let table = table.clone();
        let slots = slots.clone();
        async move {
            table
                .step_with_automatic(
                    automatic::Turn::capture(&table.state),
                    slots,
                    move |_, _| {
                        begun.send(()).unwrap();
                        wait.blocking_recv().unwrap();
                        Some(automatic::Action::Play(vec![2]))
                    },
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    {
        let mut room = tokio::time::timeout(Duration::from_secs(2), table.service.lock())
            .await
            .expect("the BACK request must reach the room while AI is calculating");
        room.handle_common_request(
            1,
            &ClientRequest {
                route: Routes::BACK as i32,
                data: serde_json::Value::Null,
            },
            GameId::UPGRADE,
            crate::game_setting::build_upgrade_settings,
        )
        .expect("BACK is a common request");
    }
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), step)
            .await
            .unwrap()
            .unwrap(),
        Step::Wait(_)
    ));
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(table.state.lock().unwrap().hands[&0], vec![1, 2]);
    assert!(!table.common.lock().unwrap().is_ai_takeover_position(0));
    assert!(receiver.try_recv().is_err());
    release.send(()).unwrap();
    let _permit = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert!(table.state.lock().unwrap().play_history.is_empty());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn old_play_cannot_reach_a_replaced_room() {
    let table = Arc::new(playing());
    let (sender, mut receiver, _) = session_sender_channel(16);
    table.senders.lock().await.insert(1, sender);
    let (begun, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let step = tokio::spawn({
        let table = table.clone();
        async move {
            table
                .step_with_automatic(
                    automatic::Turn::capture(&table.state),
                    Arc::new(Semaphore::new(1)),
                    move |_, _| {
                        begun.send(()).unwrap();
                        wait.blocking_recv().unwrap();
                        Some(automatic::Action::Play(vec![2]))
                    },
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    let replacement = tokio::time::timeout(Duration::from_secs(2), table.service.lock())
        .await
        .unwrap()
        .reset_room_common_state_for_new_game(ROOM_KEY)
        .unwrap();
    release.send(()).unwrap();
    assert!(matches!(step.await.unwrap(), Step::Wait(_)));
    assert!(table.state.lock().unwrap().play_history.is_empty());
    assert!(receiver.try_recv().is_err());
    assert!(Arc::ptr_eq(
        &replacement,
        &table
            .service
            .lock()
            .await
            .room_common_state(ROOM_KEY)
            .unwrap()
    ));
}

#[tokio::test]
async fn old_play_is_discarded_when_the_same_seat_leads_the_next_trick() {
    let table = playing();
    let room = table.service.lock().await;
    let (turn, _) = {
        table.state.lock().unwrap().hands = HashMap::from([
            (0, vec![13, 12]),
            (1, vec![3, 4]),
            (2, vec![5, 6]),
            (3, vec![7, 8]),
        ]);
        automatic::prepare(&table.state, 30, 5).unwrap()
    };
    {
        let mut state = table.state.lock().unwrap();
        for (position, card) in [13, 3, 5, 7].into_iter().enumerate() {
            assert!(!state.play_cards(position, vec![card]).unwrap().finished);
        }
        assert_eq!(state.current_position, 0);
        assert_eq!(state.trick_index, 1);
    }
    let dispatch = automatic::apply(
        ROOM_KEY,
        &table.state,
        &room,
        30,
        turn,
        Some(automatic::Action::Play(vec![12])),
    );
    assert!(dispatch.messages.is_empty());
    let state = table.state.lock().unwrap();
    assert_eq!(state.hands[&0], vec![12]);
    assert_eq!(state.play_history.len(), 4);
}

#[tokio::test]
async fn failed_automatic_play_worker_uses_a_legal_fallback() {
    let table = playing();
    assert!(matches!(
        table
            .step_with_automatic(
                automatic::Turn::capture(&table.state),
                Arc::new(Semaphore::new(1)),
                |_, _| panic!("test calculation failure")
            )
            .await,
        Step::Wait(_)
    ));
    {
        let state = table.state.lock().unwrap();
        assert_eq!(state.play_history[0].cards, vec![1]);
        assert_eq!(state.current_position, 1);
        assert_eq!(state.hands[&0], vec![2]);
    }
    assert!(table.service.lock().await.room_exists(ROOM_KEY));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bury_calculation_releases_live_locks_and_commits_notifications_in_order() {
    let table = Arc::new(burying());
    let (sender, mut receiver, _) = session_sender_channel(16);
    table.senders.lock().await.insert(1, sender);
    let (begun, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let step = tokio::spawn({
        let table = table.clone();
        async move {
            table
                .step_with_automatic(
                    automatic::Turn::capture(&table.state),
                    Arc::new(Semaphore::new(1)),
                    move |_, snapshot| {
                        begun.send(snapshot.private_hand(0)).unwrap();
                        wait.blocking_recv().unwrap();
                        Some(automatic::Action::Bury(BuryPlan {
                            trump: Some(UpgradeSuit::CLUB),
                            cards: vec![2, 3],
                        }))
                    },
                )
                .await
        }
    });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap(),
        vec![1, 2, 3],
    );
    let live_locks_released = tokio::time::timeout(Duration::from_secs(1), async {
        let _room = table.service.lock().await;
        table.state.try_lock().is_ok() && table.common.try_lock().is_ok()
    })
    .await
    .unwrap_or(false);
    let senders = table.senders.lock().await;
    release.send(()).unwrap();
    assert!(live_locks_released);
    tokio::time::timeout(Duration::from_secs(2), async {
        while table.state.lock().unwrap().phase != UpgradePhase::Play {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(table.service.try_lock().is_err());
    assert!(receiver.try_recv().is_err());
    drop(senders);
    assert!(matches!(step.await.unwrap(), Step::Wait(_)));
    let mut next_frame = || -> serde_json::Value {
        serde_json::from_str(receiver.try_recv().unwrap().to_text().unwrap()).unwrap()
    };
    let away = next_frame();
    assert_eq!(away["code"], WsCode::AWAY as i32);
    assert_eq!(away["data"]["is_ai_takeover"], true);
    assert_eq!(next_frame()["code"], UpgradeWsCode::BOTTOM_BURIED as i32);
    let hand = next_frame();
    assert_eq!(hand["code"], UpgradeWsCode::HAND_UPDATED as i32);
    assert_eq!(hand["data"]["cards"], serde_json::json!([1]));
    let snapshot = next_frame();
    assert_eq!(snapshot["code"], WsCode::TABLE_SNAPSHOT as i32);
    assert_eq!(snapshot["data"]["trump_suit"], UpgradeSuit::CLUB as i32);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn stale_bury_plan_cannot_change_a_new_trump_selection() {
    let table = burying();
    let room = table.service.lock().await;
    let (turn, snapshot) = automatic::prepare(&table.state, 30, 5).unwrap();
    let action = turn.calculate(snapshot);
    assert!(matches!(action, Some(automatic::Action::Bury(_))));
    table
        .state
        .lock()
        .unwrap()
        .select_trump(0, UpgradeSuit::CLUB)
        .unwrap();
    let dispatch = automatic::apply(ROOM_KEY, &table.state, &room, 30, turn, action);
    assert!(dispatch.messages.is_empty());
    {
        let state = table.state.lock().unwrap();
        assert_eq!(state.phase, UpgradePhase::Bury);
        assert_eq!(state.rules.trump_suit, Some(Suit::Club));
        assert_eq!(state.hands[&0], vec![1, 2, 3]);
        assert!(!table.common.lock().unwrap().is_away(0));
    }
    drop(room);
    table.step(automatic::Turn::capture(&table.state)).await;
    let state = table.state.lock().unwrap();
    assert_eq!(state.phase, UpgradePhase::Play);
    assert_eq!(state.rules.trump_suit, Some(Suit::Club));
    assert_eq!(state.hands[&0].len(), 1);
}

#[cfg(feature = "official")]
#[test]
fn ordinary_timeout_uses_fallback_while_member_and_ai_seats_use_official_ai() {
    let hands = HashMap::from([
        (0, vec![3, 103, 203, 5]),
        (1, vec![14]),
        (2, vec![27]),
        (3, vec![40]),
    ]);

    let ordinary = running(UpgradePhase::Play);
    ordinary.state.lock().unwrap().hands = hands.clone();
    ordinary.common.lock().unwrap().turn_countdown = 0;
    let (turn, snapshot) = automatic::prepare(&ordinary.state, 30, 5).unwrap();
    let fallback = snapshot.choose_fallback_play(0).unwrap();
    assert!(matches!(
        turn.calculate(snapshot),
        Some(automatic::Action::Play(cards)) if cards == fallback
    ));

    let member = running(UpgradePhase::Play);
    member.state.lock().unwrap().hands = hands.clone();
    {
        let mut base = member.common.lock().unwrap();
        base.set_member_position(0, true);
        base.turn_countdown = 0;
    }
    let (turn, snapshot) = automatic::prepare(&member.state, 30, 5).unwrap();
    let intelligent = crate::ai::decide(&snapshot, 0)
        .or_else(|| snapshot.choose_fallback_play(0))
        .unwrap();
    assert_ne!(intelligent, fallback);
    assert!(matches!(
        turn.calculate(snapshot),
        Some(automatic::Action::Play(cards)) if cards == intelligent
    ));

    let ai_seat = running(UpgradePhase::Play);
    ai_seat.state.lock().unwrap().hands = hands;
    {
        let mut base = ai_seat.common.lock().unwrap();
        base.mark_ai_position(0);
        base.turn_countdown = 0;
    }
    let (turn, snapshot) = automatic::prepare(&ai_seat.state, 30, 5).unwrap();
    let intelligent = crate::ai::decide(&snapshot, 0)
        .or_else(|| snapshot.choose_fallback_play(0))
        .unwrap();
    assert!(matches!(
        turn.calculate(snapshot),
        Some(automatic::Action::Play(cards)) if cards == intelligent
    ));
}

#[tokio::test]
async fn failed_bury_calculation_uses_legal_fallback_and_rolls_back_trump_if_bury_fails() {
    for hand in [vec![1, 2, 3], vec![1]] {
        let table = burying();
        table.state.lock().unwrap().hands.insert(0, hand.clone());
        table
            .step_with_automatic(
                automatic::Turn::capture(&table.state),
                Arc::new(Semaphore::new(1)),
                |_, _| panic!("test bury calculation failure"),
            )
            .await;
        let state = table.state.lock().unwrap();
        if hand.len() >= 2 {
            assert_eq!(state.phase, UpgradePhase::Play);
            assert_eq!(state.rules.trump_suit, Some(Suit::Spade));
            assert_eq!(state.bottom_cards, vec![1, 2]);
            assert_eq!(state.hands[&0], vec![3]);
        } else {
            assert_eq!(state.phase, UpgradePhase::Bury);
            assert!(state.rules.trump_suit.is_none());
            assert!(state.bottom_cards.is_empty());
            assert_eq!(state.hands[&0], hand);
        }
    }
}

#[tokio::test]
async fn slow_worker_falls_back_and_keeps_its_slot_until_it_finishes() {
    let table = Arc::new(playing());
    let slots = Arc::new(Semaphore::new(1));
    let (started, wait_started) = oneshot::channel();
    let (release, wait_release) = oneshot::channel::<()>();
    let task = tokio::spawn({
        let table = table.clone();
        let slots = slots.clone();
        async move {
            table
                .step_with_automatic(
                    automatic::Turn::capture(&table.state),
                    slots,
                    move |_, _| {
                        started.send(()).unwrap();
                        wait_release.blocking_recv().ok()?;
                        Some(automatic::Action::Play(vec![2]))
                    },
                )
                .await
        }
    });
    let test_timeout = Duration::from_secs(5);
    tokio::time::timeout(test_timeout, wait_started)
        .await
        .unwrap()
        .unwrap();
    let step = tokio::time::timeout(test_timeout, task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(step, Step::Wait(_)));
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(table.state.lock().unwrap().hands[&0], vec![2]);
    release.send(()).unwrap();
    let _permit = tokio::time::timeout(test_timeout, slots.acquire())
        .await
        .unwrap()
        .unwrap();
    let state = table.state.lock().unwrap();
    assert_eq!(state.play_history.len(), 1);
    assert_eq!(state.play_history[0].cards, vec![1]);
    assert_eq!(state.current_position, 1);
}

async fn control_round_trip(phase: UpgradePhase, routes: [Routes; 2]) {
    let table = if phase == UpgradePhase::Bury {
        burying()
    } else {
        playing()
    };
    {
        let mut base = table.common.lock().unwrap();
        base.mark_away(0);
        base.mark_ai_takeover_position(0);
    }
    let action = || {
        if phase == UpgradePhase::Bury {
            automatic::Action::Bury(BuryPlan {
                trump: Some(UpgradeSuit::CLUB),
                cards: vec![2, 3],
            })
        } else {
            automatic::Action::Play(vec![2])
        }
    };
    let (turn, _) = automatic::prepare(&table.state, 30, 5).unwrap();
    let before = serde_json::to_value(table.state.lock().unwrap().snapshot()).unwrap();
    let hand = table.state.lock().unwrap().hands[&0].clone();
    // Neither a polling task nor the old result can observe the intermediate state.
    let mut room = table.service.lock().await;
    for route in routes {
        room.handle_common_request(
            1,
            &ClientRequest {
                route: route as i32,
                data: serde_json::Value::Null,
            },
            GameId::UPGRADE,
            crate::game_setting::build_upgrade_settings,
        )
        .unwrap();
        let base = table.common.lock().unwrap();
        match route {
            Routes::PAUSE => assert!(base.paused),
            Routes::RESUME => assert!(!base.paused),
            Routes::BACK => assert!(!base.is_away(0) && !base.is_ai_takeover_position(0)),
            Routes::AWAY => assert!(base.is_away(0) && base.is_ai_takeover_position(0)),
            _ => unreachable!(),
        }
    }
    let dispatch = automatic::apply(ROOM_KEY, &table.state, &room, 30, turn, Some(action()));
    assert!(
        dispatch.messages.is_empty(),
        "old result must not broadcast"
    );
    assert!(
        !turn.matches(&table.state),
        "old calculation must remain invalid"
    );
    assert_eq!(
        serde_json::to_value(table.state.lock().unwrap().snapshot()).unwrap(),
        before
    );
    assert_eq!(table.state.lock().unwrap().hands[&0], hand);
    let (turn, _) =
        automatic::prepare(&table.state, 30, 5).expect("new calculation should remain available");
    let dispatch = automatic::apply(ROOM_KEY, &table.state, &room, 30, turn, Some(action()));
    assert_eq!(
        table.state.lock().unwrap().hands[&0].len(),
        hand.len() - if phase == UpgradePhase::Bury { 2 } else { 1 }
    );
    let expected = if phase == UpgradePhase::Bury {
        UpgradeWsCode::BOTTOM_BURIED as i32
    } else {
        WsCode::PLAY as i32
    };
    assert_eq!(
        dispatch
            .messages
            .iter()
            .filter(|message| message.recipient == 1
                && matches!(
                    &message.payload, OutboundPayload::Event(event) if event.code == expected
                ))
            .count(),
        1,
        "fresh result must commit exactly once"
    );
}

#[tokio::test]
async fn control_round_trip_pause_bury() {
    control_round_trip(UpgradePhase::Bury, [Routes::PAUSE, Routes::RESUME]).await;
}

#[tokio::test]
async fn control_round_trip_pause_play() {
    control_round_trip(UpgradePhase::Play, [Routes::PAUSE, Routes::RESUME]).await;
}

#[tokio::test]
async fn control_round_trip_back_bury() {
    control_round_trip(UpgradePhase::Bury, [Routes::BACK, Routes::AWAY]).await;
}

#[tokio::test]
async fn control_round_trip_back_play() {
    control_round_trip(UpgradePhase::Play, [Routes::BACK, Routes::AWAY]).await;
}

#[tokio::test]
async fn rejected_control_requests_and_chat_keep_current_work_valid() {
    let table = playing();
    let (turn, _) = automatic::prepare(&table.state, 30, 5).unwrap();
    let hand = table.state.lock().unwrap().hands[&0].len();
    let mut room = table.service.lock().await;
    for (session, route, data) in [
        (2, Routes::PAUSE, serde_json::Value::Null),
        (1, Routes::RESUME, serde_json::Value::Null),
        (1, Routes::AWAY, serde_json::Value::Null),
        (2, Routes::BACK, serde_json::Value::Null),
        (
            2,
            Routes::MESSAGE,
            serde_json::json!({ "message": "still thinking" }),
        ),
    ] {
        room.handle_common_request(
            session,
            &ClientRequest {
                route: route as i32,
                data,
            },
            GameId::UPGRADE,
            crate::game_setting::build_upgrade_settings,
        )
        .unwrap();
        assert!(turn.matches(&table.state));
    }
    let dispatch = automatic::apply(
        ROOM_KEY,
        &table.state,
        &room,
        30,
        turn,
        Some(automatic::Action::Play(vec![2])),
    );
    assert!(!dispatch.messages.is_empty());
    assert_eq!(table.state.lock().unwrap().hands[&0].len(), hand - 1);
}

#[tokio::test]
async fn other_seat_control_changes_keep_current_work_valid() {
    let table = playing();
    let (turn, _) = automatic::prepare(&table.state, 30, 5).unwrap();
    {
        let mut common = table.common.lock().unwrap();
        common.mark_away(1);
        common.mark_ai_takeover_position(1);
    }
    assert!(
        turn.matches(&table.state),
        "another seat must not cancel this turn"
    );
    table.common.lock().unwrap().clear_away_position(1);
    assert!(turn.matches(&table.state));

    let room = table.service.lock().await;
    let dispatch = automatic::apply(
        ROOM_KEY,
        &table.state,
        &room,
        30,
        turn,
        Some(automatic::Action::Play(vec![2])),
    );
    assert!(!dispatch.messages.is_empty());
    assert_eq!(table.state.lock().unwrap().hands[&0].len(), 1);
}
