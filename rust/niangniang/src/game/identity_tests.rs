use super::manual_control_tests::ready_room;
use super::tests::response;
use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[test]
fn stale_poisoned_round_cannot_panic_during_manual_action_in_replacement_room() {
    for count in [4, 6] {
        for intelligent in [false, true] {
            let (mut handler, mut service, round) = ready_room(count);
            let key = service.room_key_of(1).unwrap();
            let before = round.lock().unwrap().core.state_for(0);
            let position = before.current_position as usize;
            let hand = round.lock().unwrap().core.state_for(position).hand;
            let old = service.room_common_state(&key).unwrap();
            let current = service.reset_room_common_state_for_new_game(&key).unwrap();
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    let _round = round.lock().unwrap();
                    panic!("injected old round lock poison");
                }))
                .is_err()
            );
            let action = if intelligent {
                NiangniangAction::SetAuto { intelligent: true }
            } else {
                NiangniangAction::Play {
                    cards: vec![hand[0]],
                }
            };
            let result = catch_unwind(AssertUnwindSafe(|| {
                handler.handle_game_request(
                    &mut service,
                    position as u64 + 1,
                    ClientRequest {
                        route: NiangniangRoutes::ACTION as i32,
                        data: serde_json::json!({"action": action}),
                    },
                )
            }));
            let rejected = result.expect("old lock poison must not fail a replacement request");
            assert!(response(
                &rejected,
                NiangniangRoutes::ACTION as i32,
                WsResponseCode::NO_PERMISSION
            ));
            assert_eq!(rejected.messages.len(), 1);
            assert_eq!(rejected.messages[0].recipient, position as u64 + 1);
            assert!(service.room_exists(&key));
            assert!(Arc::ptr_eq(
                &current,
                &service.room_common_state(&key).unwrap()
            ));
            assert!(!current.is_poisoned());
            assert!(!current.lock().unwrap().stop_requested());
            assert!(!old.is_poisoned());
            assert!(round.is_poisoned());
            assert!(!handler.states.is_poisoned());
            let started = handler.start(&mut service, 1);
            assert!(response(&started, Routes::START as i32, WsResponseCode::OK));
            let replacement = handler.state(&key).unwrap();
            assert!(!Arc::ptr_eq(&replacement, &round));
            let position = replacement
                .lock()
                .unwrap()
                .core
                .state_for(0)
                .current_position as usize;
            let hand = replacement.lock().unwrap().core.state_for(position).hand;
            let played = handler.handle_game_request(
                &mut service,
                position as u64 + 1,
                ClientRequest {
                    route: NiangniangRoutes::ACTION as i32,
                    data: serde_json::json!({"action": NiangniangAction::Play {
                        cards: vec![hand[0]],
                    }}),
                },
            );
            assert!(response(
                &played,
                NiangniangRoutes::ACTION as i32,
                WsResponseCode::OK
            ));
            let after = replacement.lock().unwrap().core.state_for(position);
            assert_eq!(after.hand.len(), hand.len() - 1);
            assert!(!after.hand.contains(&hand[0]));
            assert!(round.is_poisoned());
        }
    }
}

#[test]
fn current_poisoned_round_still_reaches_request_supervision() {
    for count in [4, 6] {
        let (mut handler, mut service, round) = ready_room(count);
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
                        route: NiangniangRoutes::ACTION as i32,
                        data: serde_json::json!({"action": NiangniangAction::Play {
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
}
