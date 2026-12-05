use super::*;
use serde_json::{Value, json};

const KEY: &str = "dominoes-rejected-common";

fn request(
    handler: &mut DominoesGameHandler,
    rooms: &mut RoomService,
    session: SessionId,
    route: Routes,
    data: Value,
) -> Dispatch {
    let request = ClientRequest {
        route: route as i32,
        data,
    };
    if let Some(mut dispatch) =
        rooms.handle_common_request(session, &request, handler.game_id(), || {
            handler.build_room_settings()
        })
    {
        handler.after_common_request(rooms, session, &request, &mut dispatch);
        dispatch
    } else {
        handler.handle_game_request(rooms, session, request)
    }
}

fn started(count: usize, playing: bool) -> (DominoesGameHandler, RoomService, StateHandle) {
    let mut handler = DominoesGameHandler::default();
    let mut rooms = RoomService::default();
    for session in 1..=count as u64 {
        let joined = request(
            &mut handler,
            &mut rooms,
            session,
            Routes::JOIN,
            json!({
                "name": format!("p{session}"), "password": KEY, "game_id": GameId::DOMINOES as i32,
            }),
        );
        assert!(join_succeeded(&joined, session));
    }
    let started = request(&mut handler, &mut rooms, 1, Routes::START, json!({}));
    assert!(started.messages.iter().any(|m| serde_json::to_value(&m.payload).unwrap()["code"] == WsResponseCode::OK as i32));
    let state = handler.state_for_room(&rooms, KEY).unwrap();
    if playing {
        state.lock().unwrap().start_new_game().unwrap();
    }
    assert_eq!(
        state.lock().unwrap().phase,
        if playing {
            DominoesPhase::Play
        } else {
            DominoesPhase::StarterSelection
        }
    );
    (handler, rooms, state)
}

#[test]
fn rejected_common_requests_keep_dispatch_and_round_unchanged() {
    for count in [3, 4] {
        for playing in [false, true] {
            let (mut handler, mut rooms, state) = started(count, playing);
            for (session, route) in [
                (2, Routes::PAUSE),
                (2, Routes::RESUME),
                (1, Routes::RESUME),
                (1, Routes::BACK),
                (2, Routes::BACK),
            ] {
                let request = ClientRequest {
                    route: route as i32,
                    data: json!({}),
                };
                let before = format!("{:?}", state.lock().unwrap());
                let common = rooms.room_common_state(KEY).unwrap();
                let mut dispatch = rooms
                    .handle_common_request(session, &request, handler.game_id(), || {
                        handler.build_room_settings()
                    })
                    .unwrap();
                assert_eq!(dispatch.messages.len(), 1);
                assert_eq!(dispatch.messages[0].recipient, session);
                let reply = serde_json::to_value(&dispatch.messages[0].payload).unwrap();
                assert_eq!(reply["route"], request.route);
                assert_eq!(reply["code"], WsResponseCode::NO_PERMISSION as i32);
                let original = serde_json::to_value(&dispatch).unwrap();
                handler.after_common_request(&mut rooms, session, &request, &mut dispatch);
                assert_eq!(
                    serde_json::to_value(&dispatch).unwrap(),
                    original,
                    "count={count}, playing={playing}, {route:?}: rejection must not broadcast"
                );
                assert_eq!(format!("{:?}", state.lock().unwrap()), before);
                assert!(Arc::ptr_eq(
                    &state,
                    &handler.state_for_room(&rooms, KEY).unwrap()
                ));
                assert!(Arc::ptr_eq(&common, &rooms.room_common_state(KEY).unwrap()));
            }
        }
    }
}

#[test]
fn accepted_common_changes_still_sync_table_and_private_hands() {
    for count in [3, 4] {
        for playing in [false, true] {
            let (mut handler, mut rooms, state) = started(count, playing);
            for route in [Routes::PAUSE, Routes::RESUME, Routes::AWAY, Routes::BACK] {
                let dispatch = request(&mut handler, &mut rooms, 1, route, json!({}));
                for session in 1..=count as u64 {
                    for code in [DominoesWsCode::TABLE_SNAPSHOT, DominoesWsCode::HAND_STATE] {
                        assert_eq!(dispatch.messages.iter().filter(|m| m.recipient == session && matches!(&m.payload, OutboundPayload::Event(e) if e.code == code as i32)).count(), 1,
                            "count={count}, playing={playing}, {route:?}: successful change must sync each player");
                    }
                }
                assert_eq!(
                    rooms.is_room_paused(KEY),
                    route as i32 == Routes::PAUSE as i32
                );
                let table = serde_json::to_value(state.lock().unwrap().table_snapshot()).unwrap();
                assert_eq!(
                    table["players"][0]["away"],
                    route as i32 == Routes::AWAY as i32
                );
            }
            assert!(DominoesGameHandler::human_action_allowed(
                &state.lock().unwrap(),
                0
            ));
            assert!(Arc::ptr_eq(
                &state,
                &handler.state_for_room(&rooms, KEY).unwrap()
            ));
        }
    }
}
