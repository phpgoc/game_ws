use super::tests::{request, response};
use super::*;
use serde_json::json;

const KEY: &str = "manual-control";

pub(super) fn ready_room(count: usize) -> (NiangniangHandler, RoomService, RoundHandle) {
    let mut handler = NiangniangHandler::default();
    let mut service = RoomService::default();
    for session in 1..=count as u64 {
        assert!(response(
            &request(
                &mut handler,
                &mut service,
                session,
                Routes::JOIN as i32,
                json!({"name": format!("p{session}"), "password": KEY,
                    "game_id": GameId::NIANGNIANG as i32}),
            ),
            Routes::JOIN as i32,
            WsResponseCode::JOINED,
        ));
        if session == 1 && count == 6 {
            assert!(response(
                &request(
                    &mut handler,
                    &mut service,
                    1,
                    Routes::SETTING as i32,
                    json!({"current_configs": {"player_count": count}}),
                ),
                Routes::SETTING as i32,
                WsResponseCode::OK,
            ));
        }
    }
    assert!(response(
        &handler.start(&mut service, 1),
        Routes::START as i32,
        WsResponseCode::OK,
    ));
    let round = handler.state(KEY).unwrap();
    (handler, service, round)
}

fn act(
    handler: &mut NiangniangHandler,
    service: &mut RoomService,
    position: usize,
    action: NiangniangAction,
) -> Dispatch {
    handler.handle_game_request(
        service,
        position as u64 + 1,
        ClientRequest {
            route: NiangniangRoutes::ACTION as i32,
            data: json!({"action": action}),
        },
    )
}

fn rejects_manual_action(pass: bool) {
    for count in [4, 6] {
        for mode in ["away", "disconnected", "ai", "takeover"] {
            if !cfg!(feature = "official") && matches!(mode, "ai" | "takeover") {
                continue;
            }
            let (mut handler, mut service, round) = ready_room(count);
            if pass {
                let state = round.lock().unwrap().core.state_for(0);
                let position = state.current_position as usize;
                let hand = round.lock().unwrap().core.state_for(position).hand;
                assert!(response(
                    &act(
                        &mut handler,
                        &mut service,
                        position,
                        NiangniangAction::Play {
                            cards: vec![hand[0]]
                        },
                    ),
                    NiangniangRoutes::ACTION as i32,
                    WsResponseCode::OK,
                ));
            }
            let position = round.lock().unwrap().core.state_for(0).current_position as usize;
            let common = service.room_common_state(KEY).unwrap();
            {
                let mut base = common.lock().unwrap();
                // 独立状态标记，不假定网络客户端能伪造断线或 AI 座位。
                match mode {
                    "away" => {
                        base.away_positions.insert(position);
                    }
                    "disconnected" => {
                        base.disconnected_positions.insert(position);
                    }
                    "ai" => {
                        base.ai_positions.insert(position);
                    }
                    "takeover" => {
                        base.ai_takeover_positions.insert(position);
                    }
                    _ => unreachable!(),
                }
                round.lock().unwrap().sync_presence(&base);
            }
            let before = format!("{:?}", round.lock().unwrap().core);
            let hand = round.lock().unwrap().core.state_for(position).hand;
            let action = if pass {
                NiangniangAction::Pass
            } else {
                NiangniangAction::Play {
                    cards: vec![hand[0]],
                }
            };
            let rejected = act(&mut handler, &mut service, position, action.clone());
            assert!(
                response(
                    &rejected,
                    NiangniangRoutes::ACTION as i32,
                    WsResponseCode::NOT_IN_RANGE
                ),
                "count={count}, mode={mode}, pass={pass}: manual control must be rejected",
            );
            assert_eq!(rejected.messages.len(), 1, "no game event on rejection");
            assert_eq!(rejected.messages[0].recipient, position as u64 + 1);
            assert_eq!(format!("{:?}", round.lock().unwrap().core), before);
            {
                let mut base = common.lock().unwrap();
                base.away_positions.remove(&position);
                base.disconnected_positions.remove(&position);
                base.ai_positions.remove(&position);
                base.ai_takeover_positions.remove(&position);
            }
            let accepted = act(&mut handler, &mut service, position, action);
            assert!(response(
                &accepted,
                NiangniangRoutes::ACTION as i32,
                WsResponseCode::OK
            ));
            let after = round.lock().unwrap().core.state_for(position);
            if pass {
                assert_eq!(after.hand, hand);
                assert_ne!(after.current_position as usize, position);
            } else {
                assert_eq!(after.hand.len(), hand.len() - 1);
                assert!(!after.hand.contains(&hand[0]));
                assert_eq!(after.last_play_cards, vec![hand[0]]);
            }
            assert!(Arc::ptr_eq(
                &common,
                &service.room_common_state(KEY).unwrap()
            ));
        }
    }
}

#[test]
fn manual_play_requires_human_control_in_four_and_six_player_rooms() {
    rejects_manual_action(false);
}

#[test]
fn manual_pass_requires_human_control_in_four_and_six_player_rooms() {
    rejects_manual_action(true);
}

#[cfg(feature = "official")]
#[test]
fn basic_takeover_remains_automatic_and_invalidates_turns_when_control_changes() {
    for count in [4, 6] {
        let (mut handler, mut service, round) = ready_room(count);
        let position = round.lock().unwrap().core.state_for(0).current_position as usize;
        let common = service.room_common_state(KEY).unwrap();
        common
            .lock()
            .unwrap()
            .ai_takeover_positions
            .insert(position);
        assert!(response(
            &act(
                &mut handler,
                &mut service,
                position,
                NiangniangAction::SetAuto { intelligent: true },
            ),
            NiangniangRoutes::ACTION as i32,
            WsResponseCode::OK,
        ));
        let intelligent_turn = round.lock().unwrap().core.prepare_automatic_turn().unwrap();
        // 接管期间关闭智能偏好，普通托管仍继续且旧计算令牌必须失效。
        assert!(response(
            &act(
                &mut handler,
                &mut service,
                position,
                NiangniangAction::SetAuto { intelligent: false },
            ),
            NiangniangRoutes::ACTION as i32,
            WsResponseCode::OK,
        ));
        let mut round = round.lock().unwrap();
        round.sync_presence(&common.lock().unwrap());
        assert!(!round.core.is_current_automatic_turn(intelligent_turn.token));
        let turn = round
            .core
            .prepare_automatic_turn()
            .expect("basic takeover must still act");
        let before = round.core.state_for(position);
        assert!(!before.auto_intelligent);
        common
            .lock()
            .unwrap()
            .ai_takeover_positions
            .remove(&position);
        round.sync_presence(&common.lock().unwrap());
        assert!(!round.core.is_current_automatic_turn(turn.token));
        assert!(round.core.prepare_automatic_turn().is_none());
        common
            .lock()
            .unwrap()
            .ai_takeover_positions
            .insert(position);
        round.sync_presence(&common.lock().unwrap());
        assert!(
            !round
                .core
                .apply_automatic_action(turn.token, turn.fallback())
        );
        let current = round.core.prepare_automatic_turn().unwrap();
        let action = current.fallback();
        let NiangniangAction::Play { ref cards } = action else {
            panic!("a leading automatic seat must play cards");
        };
        let played = cards.clone();
        assert!(round.core.apply_automatic_action(current.token, action));
        assert!(
            !round
                .core
                .apply_automatic_action(current.token, current.fallback())
        );
        assert_eq!(
            round.core.state_for(position).hand.len(),
            before.hand.len() - played.len()
        );
        assert_eq!(round.core.state_for(position).last_play_cards, played);
    }
}
