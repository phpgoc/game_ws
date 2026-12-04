use super::coverage_tests::loop_room;
use super::*;

#[derive(Clone, Copy, Debug)]
enum Mode {
    NativeAi,
    Takeover,
    MemberTimeout,
    Timeout,
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("automatic action progress");
}

async fn ordered(phase: LandlordPhase, mode: Mode) {
    let (room, state, states) = loop_room();
    if matches!(mode, Mode::Takeover | Mode::MemberTimeout) {
        assert!(room.lock().await.set_session_active_membership(1, true));
    }
    let common = state.lock().unwrap().base.clone();
    let initial_hand = {
        let mut game = state.lock().unwrap();
        game.generate_card_with_seed(708_101);
        game.phase = phase;
        game.current_position = 0;
        game.call_position = 0;
        game.set_turn_countdown(0);
        if phase == LandlordPhase::Play {
            game.landlord_position = Some(0);
            game.score = 1;
            let hidden = game.hidden_cards.clone();
            game.hands.get_mut(&0).unwrap().extend(hidden);
            game.hands.get_mut(&0).unwrap().sort_unstable();
        }
        let mut base = common.lock().unwrap();
        match mode {
            Mode::NativeAi => {
                base.mark_ai_position(0);
            }
            Mode::Takeover => {
                base.mark_ai_takeover_position(0);
                base.mark_away(0);
            }
            _ => {}
        }
        game.hands[&0].clone()
    };
    let (sender, mut messages, _) = ws_common::session_sender_channel(32);
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let sending = senders.lock().await;
    let guard = room.lock().await.game_loop_guard("room").unwrap();
    start_game_loop(
        "room".into(),
        state.clone(),
        room.clone(),
        senders.clone(),
        states.clone(),
        guard,
    );
    wait_until(|| {
        let game = state.lock().unwrap();
        if matches!(mode, Mode::MemberTimeout) {
            game.is_away(0) && game.is_ai_takeover_position(0)
        } else {
            game.action_received()
        }
    })
    .await;
    assert!(state.try_lock().is_ok(), "game lock held while queuing");
    assert!(common.try_lock().is_ok(), "common lock held while queuing");
    let locked = tokio::time::timeout(Duration::from_millis(40), room.lock())
        .await
        .is_err();
    drop(sending);
    let first = tokio::time::timeout(Duration::from_secs(3), messages.recv())
        .await
        .unwrap()
        .unwrap();
    let mut event: serde_json::Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
    if matches!(mode, Mode::MemberTimeout | Mode::Timeout) {
        assert_eq!(event["code"], WsCode::AWAY as i32);
        assert_eq!(event["data"]["position"], 0);
        assert_eq!(
            event["data"]["is_ai_takeover"],
            matches!(mode, Mode::MemberTimeout)
        );
        let frame = tokio::time::timeout(Duration::from_secs(3), messages.recv())
            .await
            .unwrap()
            .unwrap();
        event = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    }
    let expected_code = if phase == LandlordPhase::CallLandlord {
        WsCode::CALL_LANDLORD
    } else {
        WsCode::PLAY
    };
    assert_eq!(event["code"], expected_code as i32);
    assert_eq!(event["data"]["name"], "p1");
    if phase == LandlordPhase::CallLandlord {
        let bid = event["data"]["score"].as_u64().unwrap() as u8;
        assert!(bid <= 3);
        if matches!(mode, Mode::Timeout) {
            assert_eq!(bid, 0);
        }
        wait_until(|| !state.lock().unwrap().action_received()).await;
        assert_eq!(state.lock().unwrap().call_history, vec![(0, bid)]);
    } else {
        let cards: Vec<i32> = serde_json::from_value(event["data"]["cards"].clone()).unwrap();
        assert!(crate::core::play::validate_play(
            crate::core::play::PlayValidationContext {
                phase,
                current_position: 0,
                hand: Some(&initial_hand),
                last_play_position: 0,
                last_play: &[],
            },
            0,
            &cards
        ));
        wait_until(|| !state.lock().unwrap().play_history.is_empty()).await;
        assert_eq!(state.lock().unwrap().play_history[0].cards, cards);
    }
    common.lock().unwrap().request_stop();
    wait_until(|| !states.lock().unwrap().contains_key("room")).await;
    assert!(
        locked,
        "{phase:?}, {mode:?}: automatic state and messages must commit under one service lock"
    );
}

#[tokio::test]
async fn native_ai_bid_is_ordered() {
    ordered(LandlordPhase::CallLandlord, Mode::NativeAi).await;
}
#[tokio::test]
async fn native_ai_play_is_ordered() {
    ordered(LandlordPhase::Play, Mode::NativeAi).await;
}
#[tokio::test]
async fn takeover_bid_is_ordered() {
    ordered(LandlordPhase::CallLandlord, Mode::Takeover).await;
}
#[tokio::test]
async fn takeover_play_is_ordered() {
    ordered(LandlordPhase::Play, Mode::Takeover).await;
}
#[tokio::test]
async fn member_timeout_bid_is_ordered() {
    ordered(LandlordPhase::CallLandlord, Mode::MemberTimeout).await;
}
#[tokio::test]
async fn member_timeout_play_is_ordered() {
    ordered(LandlordPhase::Play, Mode::MemberTimeout).await;
}
#[tokio::test]
async fn nonmember_timeout_bid_is_ordered() {
    ordered(LandlordPhase::CallLandlord, Mode::Timeout).await;
}
#[tokio::test]
async fn nonmember_timeout_play_is_ordered() {
    ordered(LandlordPhase::Play, Mode::Timeout).await;
}
