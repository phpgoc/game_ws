use super::tests::{request, response};
use super::*;

fn started_room() -> (WhoIsLandlordHandler, RoomService, RoundHandle) {
    let mut handler = WhoIsLandlordHandler::default();
    let mut service = RoomService::default();
    for session in 1..=3 {
        assert!(response(
            &request(
                &mut handler,
                &mut service,
                session,
                Routes::JOIN as i32,
                serde_json::json!({"name": format!("p{session}"), "password": "identity-room",
                    "game_id": GameId::WHO_IS_LANDLORD as i32})
            ),
            Routes::JOIN as i32,
            WsResponseCode::JOINED
        ));
    }
    assert!(response(
        &handler.start(&mut service, 1),
        Routes::START as i32,
        WsResponseCode::OK
    ));
    let round = handler.state("identity-room").unwrap();
    (handler, service, round)
}

fn views(round: &RoundHandle) -> Vec<WhoIsLandlordStateEvent> {
    let round = round.lock().unwrap();
    (0..3)
        .map(|position| round.core.state_for(position))
        .collect()
}

fn rejects_replaced_round(auto: bool) {
    for stopped in [false, true] {
        let (mut handler, mut service, round) = started_room();
        let before = views(&round);
        let position = before[0].current_position as usize;
        let old = service.room_common_state("identity-room").unwrap();
        if stopped {
            old.lock().unwrap().request_stop();
        }
        let current = service
            .reset_room_common_state_for_new_game("identity-room")
            .unwrap();
        assert!(!Arc::ptr_eq(&old, &current));
        let action = if auto {
            WhoIsLandlordAction::SetAuto { intelligent: true }
        } else {
            WhoIsLandlordAction::Play {
                cards: vec![before[position].hand[0]],
            }
        };
        let rejected = handler.handle_game_request(
            &mut service,
            position as u64 + 1,
            ClientRequest {
                route: WhoIsLandlordRoutes::ACTION as i32,
                data: serde_json::json!({"action": action}),
            },
        );
        assert!(
            response(
                &rejected,
                WhoIsLandlordRoutes::ACTION as i32,
                WsResponseCode::NO_PERMISSION
            ),
            "replaced game must reject action without changing its old round: {rejected:?}"
        );
        assert_eq!(
            rejected.messages.len(),
            1,
            "no old private state may be broadcast into the new game"
        );
        assert_eq!(rejected.messages[0].recipient, position as u64 + 1);
        assert_eq!(views(&round), before);
        assert!(!current.lock().unwrap().stop_requested());
        assert!(Arc::ptr_eq(
            &current,
            &service.room_common_state("identity-room").unwrap()
        ));
        // The same legal request remains accepted while its game still owns the room.
        if !stopped {
            service.set_room_game_state("identity-room", Box::new(RunningState { common: old }));
            let accepted = handler.handle_game_request(
                &mut service,
                position as u64 + 1,
                ClientRequest {
                    route: WhoIsLandlordRoutes::ACTION as i32,
                    data: serde_json::json!({"action": action}),
                },
            );
            assert!(response(
                &accepted,
                WhoIsLandlordRoutes::ACTION as i32,
                WsResponseCode::OK
            ));
            assert_ne!(views(&round), before);
        }
    }
}

#[test]
fn replaced_round_rejects_manual_play_without_mutating_or_broadcasting_old_state() {
    rejects_replaced_round(false);
}

#[cfg(feature = "official")]
#[test]
fn replaced_round_rejects_auto_preferences_without_mutating_or_broadcasting_old_state() {
    rejects_replaced_round(true);
}

#[test]
fn common_hook_prunes_replaced_round_without_broadcasting_old_state() {
    for stopped in [false, true] {
        let (mut handler, mut service, round) = started_room();
        let before = views(&round);
        let old = service.room_common_state("identity-room").unwrap();
        if stopped {
            old.lock().unwrap().request_stop();
        }
        let current = service
            .reset_room_common_state_for_new_game("identity-room")
            .unwrap();
        let mut dispatch = Dispatch::default();
        handler.after_common_request(
            &mut service,
            1,
            &ClientRequest {
                route: Routes::SETTING as i32,
                data: serde_json::json!({}),
            },
            &mut dispatch,
        );
        assert!(dispatch.messages.is_empty());
        assert!(handler.state("identity-room").is_none());
        assert_eq!(views(&round), before);
        assert!(!current.lock().unwrap().stop_requested());
        assert!(Arc::ptr_eq(
            &current,
            &service.room_common_state("identity-room").unwrap()
        ));
    }
}
