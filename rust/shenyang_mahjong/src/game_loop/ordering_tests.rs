use super::coverage_tests::loop_room;
use super::*;
use share_type_public::games::shenyang_mahjong::ShenyangMahjongAction;

#[derive(Clone, Copy, Debug)]
enum Case {
    Deal,
    Discard,
    Claim,
    Draw,
    NextRound,
    #[cfg(feature = "official")]
    AiDiscard,
    #[cfg(feature = "official")]
    AiClaim,
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("mahjong loop progress");
}

async fn ordered(case: Case) {
    let (room, state, states) = loop_room(1);
    let common = state.lock().unwrap().base.clone();
    {
        let room = room.lock().await;
        let mut game = state.lock().unwrap();
        game.phase = ShenyangMahjongPhase::Play;
        game.current_position = 0;
        game.dealer_position = 0;
        game.hands = HashMap::from([
            (0, vec![4, 5, 6, 11, 12, 13, 21, 22, 23, 31, 31, 32, 33, 34]),
            (1, vec![4, 4, 7, 8, 9, 11, 14, 17, 21, 24, 27, 35, 35]),
            (2, vec![1, 2, 3, 7, 8, 9, 11, 14, 17, 21, 24, 27, 35]),
            (3, vec![1, 2, 3, 7, 8, 9, 11, 14, 17, 21, 24, 27, 35]),
        ]);
        game.discards = (0..4).map(|position| (position, Vec::new())).collect();
        game.wall = vec![36, 37, 36, 37, 36, 37, 36, 37];
        game.last_drawn_tile = Some(4);
        game.set_turn_countdown(0);
        let mut claim = false;
        match case {
            Case::Deal => {
                game.phase = ShenyangMahjongPhase::Start;
                game.hands.clear();
            }
            Case::Discard => {}
            Case::Claim => {
                claim = true;
            }
            Case::Draw => {
                game.hands.get_mut(&0).unwrap().clear();
                game.last_drawn_tile = None;
            }
            Case::NextRound => {
                game.enter_settlement(Vec::new(), None, None, false);
            }
            #[cfg(feature = "official")]
            Case::AiDiscard => {
                common.lock().unwrap().mark_ai_position(0);
                game.set_turn_countdown(30);
            }
            #[cfg(feature = "official")]
            Case::AiClaim => {
                common.lock().unwrap().mark_ai_position(1);
                claim = true;
            }
        }
        if claim {
            let mut ignored = ws_common::Dispatch::default();
            assert!(perform_discard(
                &room,
                "room",
                &mut game,
                &HashMap::new(),
                &mut ignored,
                0,
                4
            ));
            let window = game
                .claim_window
                .as_mut()
                .expect("real discard opens claim window");
            assert!(window.eligible_positions.contains(&1));
            for position in window.eligible_positions.clone() {
                if position != 1 {
                    window.responses.insert(position, ClaimResponse::Pass);
                }
            }
            game.set_turn_countdown(if matches!(case, Case::Claim) { 0 } else { 30 });
        }
    }
    let (sender, mut messages, _) = ws_common::session_sender_channel(64);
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
        match case {
            Case::Deal => game.phase == ShenyangMahjongPhase::Play,
            Case::Discard => !game.discards[&0].is_empty(),
            Case::Claim => game.claim_window.is_none(),
            Case::Draw => game.phase == ShenyangMahjongPhase::Settlement,
            Case::NextRound => game.phase == ShenyangMahjongPhase::Start,
            #[cfg(feature = "official")]
            Case::AiDiscard => !game.discards[&0].is_empty(),
            #[cfg(feature = "official")]
            Case::AiClaim => game.claim_window.is_none(),
        }
    })
    .await;
    assert!(state.try_lock().is_ok(), "game lock held while queuing");
    assert!(common.try_lock().is_ok(), "common lock held while queuing");
    let locked = tokio::time::timeout(Duration::from_millis(40), room.lock())
        .await
        .is_err();
    common.lock().unwrap().request_stop();
    drop(sending);
    wait_until(|| !states.lock().unwrap().contains_key("room")).await;
    let mut events = Vec::new();
    while let Ok(frame) = messages.try_recv() {
        events.push(serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap());
    }
    assert!(!events.is_empty());
    let game = state.lock().unwrap();
    match case {
        Case::Deal => {
            assert_eq!(
                events
                    .iter()
                    .map(|event| event["code"].as_i64().unwrap())
                    .collect::<Vec<_>>(),
                vec![
                    WsCode::CHANGE_PHASE as i64,
                    WsCode::DEAL as i64,
                    WsCode::CHANGE_DEAL as i64
                ]
            );
            assert_eq!(
                events[1]["data"]["my_tiles"],
                serde_json::json!(game.hands[&0])
            );
            assert_eq!(game.hands.values().map(Vec::len).sum::<usize>(), 53);
            assert_eq!(game.hands[&game.dealer_position].len(), 14);
        }
        Case::NextRound => {
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["code"], WsCode::CHANGE_PHASE as i32);
            assert_eq!(
                events[0]["data"]["phase"],
                ShenyangMahjongPhase::Start as i32
            );
        }
        Case::Discard => {
            assert_eq!(events[0]["code"], WsCode::AWAY as i32);
            assert_eq!(events[0]["data"]["is_ai_takeover"], false);
            assert!(
                events
                    .iter()
                    .any(|event| event["code"] == WsCode::PLAY as i32
                        && event["data"]["action"] == ShenyangMahjongAction::DISCARD as i32
                        && event["data"]["tiles"] == serde_json::json!(game.discards[&0]))
            );
        }
        Case::Claim => {
            assert!(game.claim_window.is_none());
            assert!(
                events
                    .iter()
                    .any(|event| event["code"] == WsCode::PLAY as i32)
            );
            assert!((0..4).all(|position| !game.is_away(position)));
        }
        Case::Draw => {
            assert!(
                game.settlement
                    .as_ref()
                    .unwrap()
                    .winner_positions
                    .is_empty()
            );
            assert!(
                events
                    .iter()
                    .any(|event| event["code"] == WsCode::GAME_OVER as i32)
            );
            assert_eq!(game.player_scores.values().sum::<i32>(), 0);
        }
        #[cfg(feature = "official")]
        Case::AiDiscard => {
            assert!(!game.is_away(0));
            assert!(
                events
                    .iter()
                    .any(|event| event["code"] == WsCode::PLAY as i32
                        && event["data"]["action"] == ShenyangMahjongAction::DISCARD as i32
                        && event["data"]["tiles"] == serde_json::json!(game.discards[&0]))
            );
        }
        #[cfg(feature = "official")]
        Case::AiClaim => {
            assert!(game.claim_window.is_none());
            assert!(!game.is_away(1));
        }
    }
    assert!(
        locked,
        "{case:?}: mahjong state and notifications must commit under one service lock"
    );
}

#[tokio::test]
async fn background_deal_is_ordered() {
    ordered(Case::Deal).await;
}
#[tokio::test]
async fn background_timeout_discard_is_ordered() {
    ordered(Case::Discard).await;
}
#[tokio::test]
async fn background_timeout_claim_is_ordered() {
    ordered(Case::Claim).await;
}
#[tokio::test]
async fn background_draw_settlement_is_ordered() {
    ordered(Case::Draw).await;
}
#[tokio::test]
async fn background_next_round_is_ordered() {
    ordered(Case::NextRound).await;
}
#[cfg(feature = "official")]
#[tokio::test]
async fn background_ai_discard_is_ordered() {
    ordered(Case::AiDiscard).await;
}
#[cfg(feature = "official")]
#[tokio::test]
async fn background_ai_claim_is_ordered() {
    ordered(Case::AiClaim).await;
}
