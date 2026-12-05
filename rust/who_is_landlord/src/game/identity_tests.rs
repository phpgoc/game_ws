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

#[test]
fn stale_poisoned_round_cannot_panic_during_manual_action_in_replacement_room() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    for intelligent in [false, true] {
        let (mut handler, mut service, round) = started_room();
        let before = views(&round);
        let position = before[0].current_position as usize;
        let old = service.room_common_state("identity-room").unwrap();
        let current = service
            .reset_room_common_state_for_new_game("identity-room")
            .unwrap();
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _round = round.lock().unwrap();
                panic!("injected old round lock poison");
            }))
            .is_err()
        );
        let action = if intelligent {
            WhoIsLandlordAction::SetAuto { intelligent: true }
        } else {
            WhoIsLandlordAction::Play {
                cards: vec![before[position].hand[0]],
            }
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            handler.handle_game_request(
                &mut service,
                position as u64 + 1,
                ClientRequest {
                    route: WhoIsLandlordRoutes::ACTION as i32,
                    data: serde_json::json!({"action": action}),
                },
            )
        }));
        let rejected = result.expect("old lock poison must not fail a replacement request");
        assert!(response(
            &rejected,
            WhoIsLandlordRoutes::ACTION as i32,
            WsResponseCode::NO_PERMISSION
        ));
        assert_eq!(rejected.messages.len(), 1);
        assert_eq!(rejected.messages[0].recipient, position as u64 + 1);
        assert!(service.room_exists("identity-room"));
        assert!(Arc::ptr_eq(
            &current,
            &service.room_common_state("identity-room").unwrap()
        ));
        assert!(!current.is_poisoned());
        assert!(!current.lock().unwrap().stop_requested());
        assert!(!old.is_poisoned());
        assert!(round.is_poisoned());
        assert!(!handler.states.is_poisoned());
        let started = handler.start(&mut service, 1);
        assert!(response(&started, Routes::START as i32, WsResponseCode::OK));
        let replacement = handler.state("identity-room").unwrap();
        assert!(!Arc::ptr_eq(&replacement, &round));
        let view = replacement.lock().unwrap().core.state_for(0);
        let position = view.current_position as usize;
        let hand = replacement.lock().unwrap().core.state_for(position).hand;
        let played = handler.handle_game_request(
            &mut service,
            position as u64 + 1,
            ClientRequest {
                route: WhoIsLandlordRoutes::ACTION as i32,
                data: serde_json::json!({"action": WhoIsLandlordAction::Play {
                    cards: vec![hand[0]],
                }}),
            },
        );
        assert!(response(
            &played,
            WhoIsLandlordRoutes::ACTION as i32,
            WsResponseCode::OK
        ));
        let after = replacement.lock().unwrap().core.state_for(position);
        assert_eq!(after.hand.len(), hand.len() - 1);
        assert!(!after.hand.contains(&hand[0]));
        assert!(round.is_poisoned());
    }
}

#[test]
fn current_poisoned_round_still_reaches_request_supervision() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let (mut handler, mut service, round) = started_room();
    let state = round.lock().unwrap().core.state_for(0);
    let position = state.current_position as usize;
    let hand = round.lock().unwrap().core.state_for(position).hand;
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _round = round.lock().unwrap();
            panic!("injected current round lock poison");
        }))
        .is_err()
    );
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            handler.handle_game_request(
                &mut service,
                position as u64 + 1,
                ClientRequest {
                    route: WhoIsLandlordRoutes::ACTION as i32,
                    data: serde_json::json!({"action": WhoIsLandlordAction::Play {
                        cards: vec![hand[0]],
                    }}),
                },
            )
        }))
        .is_err()
    );
    assert!(round.is_poisoned());
    assert!(!handler.states.is_poisoned());
}
