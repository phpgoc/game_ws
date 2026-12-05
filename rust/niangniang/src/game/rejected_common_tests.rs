use super::tests::{request, response};
use super::*;
use serde_json::json;

const KEY: &str = "rejected-common";

fn started(count: usize) -> (NiangniangHandler, RoomService, RoundHandle) {
    let mut handler = NiangniangHandler::default();
    let mut service = RoomService::default();
    for session in 1..=count as u64 {
        let joined = request(
            &mut handler,
            &mut service,
            session,
            Routes::JOIN as i32,
            json!({"name": format!("p{session}"), "password": KEY, "game_id": GameId::NIANGNIANG as i32}),
        );
        assert!(response(
            &joined,
            Routes::JOIN as i32,
            WsResponseCode::JOINED
        ));
        if session == 1 && count == 6 {
            let setting = request(
                &mut handler,
                &mut service,
                1,
                Routes::SETTING as i32,
                json!({"current_configs": {"player_count": 6}}),
            );
            assert!(response(
                &setting,
                Routes::SETTING as i32,
                WsResponseCode::OK
            ));
        }
    }
    let started = request(
        &mut handler,
        &mut service,
        1,
        Routes::START as i32,
        json!({}),
    );
    assert!(response(&started, Routes::START as i32, WsResponseCode::OK));
    let round = handler.state(KEY).unwrap();
    (handler, service, round)
}

#[test]
fn rejected_common_requests_keep_dispatch_and_round_unchanged() {
    for &count in &[4, 6] {
        let (mut handler, mut service, round) = started(count);
        for (session, route, data) in [
            (2, Routes::PAUSE, json!({})),
            (2, Routes::RESUME, json!({})),
            (1, Routes::RESUME, json!({})),
            (2, Routes::DISBAND, json!({})),
            (
                1,
                Routes::SETTING,
                json!({"current_configs": {"unknown": 1}}),
            ),
            (2, Routes::SETTING, json!({"current_configs": {}})),
            (1, Routes::SWAP, json!({"a": 1, "b": 2})),
            (1, Routes::ADD_AI, json!({"count": 1})),
            (2, Routes::ADD_AI, json!({"count": 1})),
            (1, Routes::REMOVE_AI, json!({"position": 1})),
            (2, Routes::REMOVE_AI, json!({"position": 1})),
            (1, Routes::BACK, json!({})),
            (2, Routes::BACK, json!({})),
            (1, Routes::MESSAGE, json!({"message": 9})),
            (
                2,
                Routes::MESSAGE,
                json!({"message": "x".repeat(4 * 1024 + 1)}),
            ),
        ] {
            let request = ClientRequest {
                route: route as i32,
                data,
            };
            let before = format!("{:?}", round.lock().unwrap().core);
            let common = service.room_common_state(KEY).unwrap();
            let common_before = format!("{:?}", common.lock().unwrap());
            let mut dispatch = service
                .handle_common_request(session, &request, GameId::NIANGNIANG, || {
                    handler.build_room_settings()
                })
                .unwrap();
            assert_eq!(dispatch.messages.len(), 1);
            assert_eq!(dispatch.messages[0].recipient, session);
            let reply = serde_json::to_value(&dispatch.messages[0].payload).unwrap();
            assert_eq!(reply["route"], request.route);
            assert!(
                [
                    WsResponseCode::NO_PERMISSION,
                    WsResponseCode::NOT_IN_RANGE,
                    WsResponseCode::ERROR_FORMAT,
                ]
                .into_iter()
                .any(|code| reply["code"] == code as i32),
                "expected a concrete rejection: {reply}"
            );
            let original = serde_json::to_value(&dispatch).unwrap();
            handler.after_common_request(&mut service, session, &request, &mut dispatch);
            assert_eq!(
                serde_json::to_value(&dispatch).unwrap(),
                original,
                "count={count}, session={session}, route={route:?}: rejection must not append snapshots"
            );
            assert_eq!(format!("{:?}", round.lock().unwrap().core), before);
            assert_eq!(format!("{:?}", common.lock().unwrap()), common_before);
            assert!(Arc::ptr_eq(&round, &handler.state(KEY).unwrap()));
            assert!(Arc::ptr_eq(
                &common,
                &service.room_common_state(KEY).unwrap()
            ));
        }
    }
}

#[test]
fn accepted_common_changes_still_sync_presence_and_snapshots() {
    for &count in &[4, 6] {
        let (mut handler, mut service, round) = started(count);
        for route in [Routes::PAUSE, Routes::RESUME, Routes::AWAY, Routes::BACK] {
            let dispatch = request(&mut handler, &mut service, 1, route as i32, json!({}));
            let views = dispatch
                .messages
                .iter()
                .filter_map(|delivery| match &delivery.payload {
                    OutboundPayload::Event(event)
                        if event.code == NiangniangWsCode::STATE as i32 =>
                    {
                        Some((delivery.recipient, event.data.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                views.len(),
                count,
                "successful {route:?} retains game synchronization"
            );
            for (session, view) in views {
                assert_eq!(view["self_position"], session - 1);
                assert_eq!(
                    view["players"][0]["away"],
                    route as i32 == Routes::AWAY as i32
                );
            }
            assert_eq!(
                service.is_room_paused(KEY),
                route as i32 == Routes::PAUSE as i32
            );
            assert!(Arc::ptr_eq(&round, &handler.state(KEY).unwrap()));
        }
        let state = round.lock().unwrap().core.state_for(0);
        let position = state.current_position as usize;
        let hand = round.lock().unwrap().core.state_for(position).hand;
        let played = request(
            &mut handler,
            &mut service,
            position as u64 + 1,
            NiangniangRoutes::ACTION as i32,
            json!({"action": {"type": "Play", "data": {"cards": [hand[0]]}}}),
        );
        assert!(response(
            &played,
            NiangniangRoutes::ACTION as i32,
            WsResponseCode::OK
        ));
        assert_eq!(
            round.lock().unwrap().core.state_for(position).hand.len(),
            hand.len() - 1
        );
    }
}

#[test]
fn accepted_chat_preserves_dispatch_and_round_without_private_snapshots() {
    for &count in &[4, 6] {
        let (mut handler, mut service, round) = started(count);
        for (session, text) in [(1, "hello".to_owned()), (2, "界".repeat(1365) + "x")] {
            assert!(text.len() <= 4 * 1024);
            let request = ClientRequest {
                route: Routes::MESSAGE as i32,
                data: json!({"message": text}),
            };
            let before = format!("{:?}", round.lock().unwrap().core);
            let common = service.room_common_state(KEY).unwrap();
            let common_before = format!("{:?}", common.lock().unwrap());
            let mut dispatch = service
                .handle_common_request(session, &request, GameId::NIANGNIANG, || {
                    handler.build_room_settings()
                })
                .unwrap();
            assert_eq!(dispatch.messages.len(), count);
            let mut recipients = dispatch
                .messages
                .iter()
                .map(|m| m.recipient)
                .collect::<Vec<_>>();
            recipients.sort_unstable();
            assert_eq!(recipients, (1..=count as u64).collect::<Vec<_>>());
            for delivery in &dispatch.messages {
                let payload = serde_json::to_value(&delivery.payload).unwrap();
                if delivery.recipient == session {
                    assert_eq!(payload["route"], Routes::MESSAGE as i32);
                    assert_eq!(payload["code"], WsResponseCode::OK as i32);
                } else {
                    assert_eq!(payload["code"], WsCode::MESSAGE as i32);
                    assert_eq!(payload["data"]["name"], format!("p{session}"));
                    assert_eq!(payload["data"]["message"], text);
                }
            }
            let original = serde_json::to_value(&dispatch).unwrap();
            handler.after_common_request(&mut service, session, &request, &mut dispatch);
            assert_eq!(
                serde_json::to_value(&dispatch).unwrap(),
                original,
                "count={count}: accepted chat must not append game snapshots"
            );
            assert_eq!(format!("{:?}", round.lock().unwrap().core), before);
            assert_eq!(format!("{:?}", common.lock().unwrap()), common_before);
            assert!(Arc::ptr_eq(&round, &handler.state(KEY).unwrap()));
            assert!(Arc::ptr_eq(
                &common,
                &service.room_common_state(KEY).unwrap()
            ));
        }
        let position = round.lock().unwrap().core.state_for(0).current_position as usize;
        let hand = round.lock().unwrap().core.state_for(position).hand;
        let played = request(
            &mut handler,
            &mut service,
            position as u64 + 1,
            NiangniangRoutes::ACTION as i32,
            json!({"action": {"type": "Play", "data": {"cards": [hand[0]]}}}),
        );
        assert!(response(
            &played,
            NiangniangRoutes::ACTION as i32,
            WsResponseCode::OK
        ));
        assert_eq!(
            round.lock().unwrap().core.state_for(position).hand.len(),
            hand.len() - 1
        );
    }
}
