use super::*;
use crate::game_state::ClaimWindowState;

const ROOM: &str = "manual-control";

fn ready_room() -> (RoomService, ShenyangMahjongGameHandler, LoopStateHandle) {
    let mut rooms = RoomService::default();
    for session in 1..=4 {
        let dispatch = rooms
            .handle_common_request(
                session,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: serde_json::json!({"name": format!("p{session}"), "password": ROOM,
                    "game_id": GameId::SHENYANG_MAHJONG as i32}),
                },
                GameId::SHENYANG_MAHJONG,
                build_shenyang_mahjong_settings,
            )
            .unwrap();
        assert_eq!(response_code(&dispatch), WsResponseCode::JOINED as i32);
    }
    let common = rooms.room_common_state(ROOM).unwrap();
    let state = Arc::new(std::sync::Mutex::new(ShenyangMahjongLoopState::new(common)));
    {
        let mut state = state.lock().unwrap();
        state.phase = ShenyangMahjongPhase::Play;
        state.current_position = 0;
        state
            .hands
            .insert(0, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14, 15]);
        state.wall = vec![21, 22, 23, 24];
        state.set_turn_countdown(20);
    }
    rooms.set_room_game_state(
        ROOM,
        Box::new(ShenyangMahjongGameState::from_loop_state(state.clone())),
    );
    let handler = ShenyangMahjongGameHandler::default();
    handler
        .loop_states
        .lock()
        .unwrap()
        .insert(ROOM.into(), state.clone());
    (rooms, handler, state)
}

fn response_code(dispatch: &Dispatch) -> i32 {
    dispatch
        .messages
        .iter()
        .find_map(|message| match &message.payload {
            ws_common::OutboundPayload::Response(ws_common::RequestResponse::WithoutData(
                reply,
            )) => Some(reply.code as i32),
            ws_common::OutboundPayload::Response(ws_common::RequestResponse::WithData(reply)) => {
                Some(reply.code as i32)
            }
            _ => None,
        })
        .expect("response")
}

fn assert_manual_control(claim: bool, contextual: bool) {
    for mode in ["away", "takeover", "ai", "disconnected"] {
        let (mut rooms, handler, state) = ready_room();
        if claim {
            let mut state = state.lock().unwrap();
            state.current_position = 1;
            state.discards.insert(3, vec![1]);
            state.claim_window = Some(ClaimWindowState {
                tile: 1,
                from_position: 3,
                kind: ClaimWindowKind::Discard,
                eligible_positions: vec![0, 2],
                responses: HashMap::new(),
            });
        }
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
        let mut data = if claim {
            serde_json::json!({"action": ShenyangMahjongAction::PASS, "tiles": []})
        } else {
            serde_json::json!({"action": ShenyangMahjongAction::DISCARD, "tiles": [15], "target_tile": 15})
        };
        if contextual {
            data["action_context"] =
                serde_json::to_value(state.lock().unwrap().action_context()).unwrap();
        }
        let before = format!("{:?}", state.lock().unwrap());
        let rejected = handler.handle_play(&mut rooms, 1, data.clone());
        assert_eq!(
            response_code(&rejected),
            WsResponseCode::NO_PERMISSION as i32,
            "claim={claim}, mode={mode}: automated seat must reject manual action"
        );
        assert_eq!(rejected.messages.len(), 1, "no game event may be broadcast");
        assert_eq!(rejected.messages[0].recipient, 1);
        assert_eq!(
            format!("{:?}", state.lock().unwrap()),
            before,
            "claim={claim}, mode={mode}: rejected action must preserve the whole round"
        );
        {
            let mut base = common.lock().unwrap();
            base.clear_away();
            base.ai_positions.remove(&0);
            base.disconnected_positions.remove(&0);
        }
        let accepted = handler.handle_play(&mut rooms, 1, data);
        assert_eq!(
            response_code(&accepted),
            WsResponseCode::OK as i32,
            "claim={claim}, mode={mode}: restoring control must accept the same legal action"
        );
        let state = state.lock().unwrap();
        if claim {
            assert!(common.lock().unwrap().action_received);
            assert_eq!(
                state.claim_window.as_ref().unwrap().responses.get(&0),
                Some(&ClaimResponse::Pass)
            );
        } else {
            assert!(!state.hands[&0].contains(&15));
            assert_eq!(state.discards[&0].last(), Some(&15));
        }
    }
}

#[test]
fn automatic_seat_rejects_manual_discard_until_control_returns() {
    for contextual in [false, true] {
        assert_manual_control(false, contextual);
    }
}

#[test]
fn automatic_seat_rejects_manual_claim_response_until_control_returns() {
    for contextual in [false, true] {
        assert_manual_control(true, contextual);
    }
}
