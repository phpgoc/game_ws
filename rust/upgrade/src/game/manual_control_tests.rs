use super::*;
use serde_json::json;
use share_type_public::{UpgradePhase, UpgradeRoutes, UpgradeSuit};
use upgrade_common::{Rank, Suit};

const ROOM: &str = "manual-control";

fn ready_room(action: &str) -> (UpgradeGameHandler, RoomService, UpgradeStateHandle) {
    let mut rooms = RoomService::default();
    let handler = UpgradeGameHandler::default();
    for session in 1..=4 {
        let joined = rooms
            .handle_common_request(
                session,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: json!({"name": format!("p{session}"), "password": ROOM,
                    "game_id": GameId::UPGRADE as i32}),
                },
                GameId::UPGRADE,
                || handler.build_room_settings(),
            )
            .unwrap();
        assert_eq!(response_code(&joined), WsResponseCode::JOINED as i32);
    }
    let common = rooms.room_common_state(ROOM).unwrap();
    let mut game = UpgradeGameState::from_common(common);
    game.dealer_position = 0;
    game.current_position = 0;
    game.hands = HashMap::from([
        (0, vec![1, 2, 3]),
        (1, vec![14]),
        (2, vec![27]),
        (3, vec![40]),
    ]);
    game.set_turn_countdown(20);
    match action {
        "play" => {
            game.phase = UpgradePhase::Play;
            game.rules.trump_suit = Some(Suit::Heart);
        }
        "bury" => {
            game.phase = UpgradePhase::Bury;
            game.rules.trump_suit = Some(Suit::Heart);
            game.rules.bottom_card_count = 2;
        }
        "select" => {
            game.phase = UpgradePhase::Bury;
            game.round_index = 1;
            game.rules.trump_suit = None;
        }
        "declare" => {
            game.phase = UpgradePhase::Deal;
            game.round_index = 0;
            game.rules.target_rank = Rank::Three;
            game.hands.insert(0, vec![2]);
        }
        _ => unreachable!(),
    }
    let state = Arc::new(std::sync::Mutex::new(game));
    rooms.set_room_game_state(
        ROOM,
        Box::new(UpgradeGameStateHandle {
            inner: state.clone(),
        }),
    );
    handler
        .states
        .lock()
        .unwrap()
        .insert(ROOM.into(), state.clone());
    (handler, rooms, state)
}

fn response_code(dispatch: &Dispatch) -> i32 {
    dispatch
        .messages
        .iter()
        .find_map(|message| match &message.payload {
            OutboundPayload::Response(RequestResponse::WithoutData(reply)) => {
                Some(reply.code as i32)
            }
            OutboundPayload::Response(RequestResponse::WithData(reply)) => Some(reply.code as i32),
            _ => None,
        })
        .expect("response")
}

fn assert_manual_control(action: &str) {
    for mode in ["away", "takeover", "ai", "disconnected"] {
        let (mut handler, mut rooms, state) = ready_room(action);
        let common = state.lock().unwrap().base.clone();
        {
            let mut base = common.lock().unwrap();
            match mode {
                "away" => {
                    base.mark_away(0);
                }
                "takeover" => {
                    base.mark_ai_takeover_position(0);
                }
                "ai" => {
                    base.mark_ai_position(0);
                }
                "disconnected" => {
                    base.mark_disconnected(0);
                }
                _ => unreachable!(),
            }
        }
        let (route, data) = match action {
            "play" => (Routes::PLAY as i32, json!({"cards": [1]})),
            "bury" => (UpgradeRoutes::BURY_BOTTOM as i32, json!({"cards": [1, 2]})),
            "select" => (
                UpgradeRoutes::SELECT_TRUMP as i32,
                json!({"trump_suit": UpgradeSuit::SPADE}),
            ),
            "declare" => (UpgradeRoutes::DECLARE_TRUMP as i32, json!({"cards": [2]})),
            _ => unreachable!(),
        };
        // 独立设置标记验证服务状态边界，不假定客户端可以伪造断线或 AI 座位。
        let before = format!("{:?}", state.lock().unwrap());
        let rejected = handler.handle_game_request(
            &mut rooms,
            1,
            ClientRequest {
                route,
                data: data.clone(),
            },
        );
        assert_eq!(
            response_code(&rejected),
            WsResponseCode::NO_PERMISSION as i32,
            "action={action}, mode={mode}: non-human control must reject manual action"
        );
        assert_eq!(rejected.messages.len(), 1, "no game event may be broadcast");
        assert_eq!(rejected.messages[0].recipient, 1);
        assert_eq!(
            format!("{:?}", state.lock().unwrap()),
            before,
            "action={action}, mode={mode}: rejection must preserve the entire round"
        );
        {
            let mut base = common.lock().unwrap();
            base.clear_away();
            base.ai_positions.remove(&0);
            base.disconnected_positions.remove(&0);
        }
        let accepted = handler.handle_game_request(&mut rooms, 1, ClientRequest { route, data });
        assert_eq!(
            response_code(&accepted),
            WsResponseCode::OK as i32,
            "action={action}, mode={mode}: returning control must allow the same legal action"
        );
        {
            let committed = state.lock().unwrap();
            match action {
                "play" => {
                    assert_eq!(committed.current_trick.last().unwrap().cards, vec![1]);
                    assert_eq!(committed.hands[&0], vec![2, 3]);
                }
                "bury" => {
                    assert_eq!(committed.bottom_cards, vec![1, 2]);
                    assert_eq!(committed.hands[&0], vec![3]);
                    assert_eq!(committed.phase, UpgradePhase::Play);
                }
                "select" => assert_eq!(committed.rules.trump_suit, Some(Suit::Spade)),
                "declare" => {
                    assert_eq!(committed.declaration.as_ref().unwrap().cards, vec![2]);
                    assert_eq!(committed.rules.trump_suit, Some(Suit::Spade));
                }
                _ => unreachable!(),
            }
        }
        assert!(Arc::ptr_eq(
            &common,
            &rooms.room_common_state(ROOM).unwrap()
        ));
    }
}

#[test]
fn automatic_seat_rejects_manual_play_until_control_returns() {
    assert_manual_control("play");
}

#[test]
fn automatic_seat_rejects_manual_bury_until_control_returns() {
    assert_manual_control("bury");
}

#[test]
fn automatic_seat_rejects_manual_trump_selection_until_control_returns() {
    assert_manual_control("select");
}

#[test]
fn automatic_seat_rejects_manual_trump_declaration_until_control_returns() {
    assert_manual_control("declare");
}

#[test]
fn invalid_card_ownership_is_rejected_before_shape_processing() {
    for following in [false, true] {
        for cards in [
            vec![1; 8_000],
            vec![1, 1],
            vec![1, 14],
            vec![3, 29],
            vec![i32::MIN],
        ] {
            let (mut handler, mut rooms, state) = ready_room("play");
            if following {
                state
                    .lock()
                    .unwrap()
                    .current_trick
                    .push(share_type_public::WsUpgradePlayedCards {
                        position: 3,
                        name: "p4".into(),
                        cards: vec![101],
                    });
            }
            let common = state.lock().unwrap().base.clone();
            let before = format!("{:?}", state.lock().unwrap());
            // 使用状态接口的错误类型证明先检查了归属，而非碰巧被牌型/阶段挡住。
            let error = state
                .lock()
                .unwrap()
                .play_cards(0, cards.clone())
                .unwrap_err();
            assert_eq!(error, "card is not in hand");
            assert_eq!(format!("{:?}", state.lock().unwrap()), before);
            let rejected = handler.handle_game_request(
                &mut rooms,
                1,
                ClientRequest {
                    route: Routes::PLAY as i32,
                    data: json!({"cards": cards}),
                },
            );
            assert_eq!(
                response_code(&rejected),
                WsResponseCode::NO_PERMISSION as i32
            );
            assert_eq!(rejected.messages.len(), 1);
            assert_eq!(rejected.messages[0].recipient, 1);
            assert_eq!(format!("{:?}", state.lock().unwrap()), before);
            assert!(Arc::ptr_eq(
                &common,
                &rooms.room_common_state(ROOM).unwrap()
            ));
            let accepted = handler.handle_game_request(
                &mut rooms,
                1,
                ClientRequest {
                    route: Routes::PLAY as i32,
                    data: json!({"cards": [1]}),
                },
            );
            assert_eq!(response_code(&accepted), WsResponseCode::OK as i32);
            assert_eq!(state.lock().unwrap().hands[&0], vec![2, 3]);
        }
    }
}

#[test]
fn distinct_deck_copies_remain_playable_after_ownership_validation() {
    for following in [false, true] {
        let (mut handler, mut rooms, state) = ready_room("play");
        {
            let mut game = state.lock().unwrap();
            game.hands.insert(0, vec![1, 101, 2, 3]);
            if following {
                game.current_trick
                    .push(share_type_public::WsUpgradePlayedCards {
                        position: 3,
                        name: "p4".into(),
                        cards: vec![14, 114],
                    });
            }
        }
        let accepted = handler.handle_game_request(
            &mut rooms,
            1,
            ClientRequest {
                route: Routes::PLAY as i32,
                data: json!({"cards": [1, 101]}),
            },
        );
        assert_eq!(response_code(&accepted), WsResponseCode::OK as i32);
        let game = state.lock().unwrap();
        assert_eq!(game.hands[&0], vec![2, 3]);
        assert_eq!(game.current_trick.last().unwrap().cards, vec![1, 101]);
        assert_eq!(game.current_position, 1);
    }
}
