use super::*;
use serde_json::json;

use super::duplicate_request_tests::{build_state, facts};

fn assert_manual_control(phase: LandlordPhase) {
    for mode in ["away", "takeover", "disconnected", "ai"] {
        let mut room = RoomService::with_ai_players_enabled(true);
        for session in 1..=3 {
            room.connect(session);
            room.handle_common_request(
                session,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: json!({"name": format!("P{session}"), "password": "manual-control",
                        "game_id": GameId::LANDLORD as i32}),
                },
                GameId::LANDLORD,
                build_landlord_settings,
            )
            .unwrap();
        }
        let state = build_state(&mut room, "manual-control", phase);
        let mut handler = LandlordGameHandler::default();
        handler
            .loop_states
            .lock()
            .unwrap()
            .insert("manual-control".into(), state.clone());
        let base = state.lock().unwrap().base.clone();
        {
            let mut base = base.lock().unwrap();
            match mode {
                "away" => {
                    base.mark_away(0);
                }
                "takeover" => {
                    base.mark_ai_takeover_position(0);
                }
                "disconnected" => {
                    base.mark_disconnected(0);
                }
                "ai" => {
                    base.mark_ai_position(0);
                }
                _ => unreachable!(),
            }
        }
        let (route, data) = if phase == LandlordPhase::CallLandlord {
            (LandlordRoutes::CALL_LANDLORD as i32, json!({"score": 3}))
        } else {
            (Routes::PLAY as i32, json!({"cards": [3]}))
        };
        let before = facts(&state);
        let rejected = handler.handle_game_request(
            &mut room,
            1,
            ClientRequest {
                route,
                data: data.clone(),
            },
        );
        assert_eq!(
            facts(&state),
            before,
            "{phase:?} {mode} must not mutate the pending turn"
        );
        assert_eq!(
            rejected.messages.len(),
            1,
            "rejection must not broadcast a game event"
        );
        assert!(matches!(&rejected.messages[0].payload,
            OutboundPayload::Response(RequestResponse::WithoutData(reply))
                if reply.route == route && reply.code as i32 == WsResponseCode::NO_PERMISSION as i32));
        {
            let mut base = base.lock().unwrap();
            base.clear_away();
            base.ai_positions.remove(&0);
            base.disconnected_positions.remove(&0);
        }
        let accepted = handler.handle_game_request(&mut room, 1, ClientRequest { route, data });
        assert!(
            accepted
                .messages
                .iter()
                .any(|delivery| matches!(&delivery.payload,
            OutboundPayload::Response(RequestResponse::WithoutData(reply))
                if reply.route == route && reply.code as i32 == WsResponseCode::OK as i32)),
            "{phase:?} {mode}: returning control must allow the same legal action"
        );
        assert!(state.lock().unwrap().action_received());
    }
}

#[test]
fn automatic_seat_rejects_manual_bidding_until_control_returns() {
    assert_manual_control(LandlordPhase::CallLandlord);
}

#[test]
fn automatic_seat_rejects_manual_play_until_control_returns() {
    assert_manual_control(LandlordPhase::Play);
}
