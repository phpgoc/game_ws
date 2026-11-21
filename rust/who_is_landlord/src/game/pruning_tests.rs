use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

struct ReplacingCommon {
    registry: Registry,
    replacement: RoundHandle,
    common: Arc<std::sync::Mutex<ws_common::CommonGameState>>,
}

impl ws_common::GameState for ReplacingCommon {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<ws_common::CommonGameState>> {
        self.registry
            .try_lock()
            .expect("game callback must not hold registry lock")
            .insert("old".to_owned(), self.replacement.clone());
        self.common.clone()
    }
}

#[test]
fn pruning_preserves_replacement_installed_during_room_callback() {
    let mut handler = WhoIsLandlordHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "old", 1);
    start_room(&mut handler, &mut rooms, "replacement", 11);
    let old_common = rooms.room_common_state("old").unwrap();

    let common = rooms.room_common_state("replacement").unwrap();
    let replacement = handler.states.lock().unwrap()["replacement"].clone();
    rooms.set_room_game_state(
        "old",
        Box::new(ReplacingCommon {
            registry: handler.states.clone(),
            replacement: replacement.clone(),
            common: common.clone(),
        }),
    );
    handler.prune(&rooms);
    assert!(Arc::ptr_eq(
        &handler.states.lock().unwrap()["old"],
        &replacement
    ));
    assert!(Arc::ptr_eq(
        &rooms.room_common_state("old").unwrap(),
        &common
    ));
    assert!(!old_common.is_poisoned());
}

#[test]
fn failed_action_does_not_poison_the_shared_registry() {
    let mut handler = WhoIsLandlordHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "broken", 1);
    start_room(&mut handler, &mut rooms, "healthy", 11);
    let broken = handler.states.lock().unwrap()["broken"].clone();
    poison(&broken);
    let _ = catch_unwind(AssertUnwindSafe(|| {
        handler.handle_game_request(
        &mut rooms, 1, ClientRequest {
            route: WhoIsLandlordRoutes::ACTION as i32,
            data: serde_json::json!({"action": WhoIsLandlordAction::SetAuto { intelligent: true }}),
        },
    )
    }));
    assert!(
        !handler.states.is_poisoned(),
        "action failure must stay in its own room"
    );
    start_room(&mut handler, &mut rooms, "next", 21);
}

#[test]
fn common_hook_skips_broken_room_and_keeps_processing_stopped_rooms() {
    for poison_common in [false, true] {
        let mut handler = WhoIsLandlordHandler::default();
        let mut rooms = RoomService::default();
        start_room(&mut handler, &mut rooms, "broken", 1);
        start_room(&mut handler, &mut rooms, "healthy", 11);
        start_room(&mut handler, &mut rooms, "stopped", 21);
        let broken = handler.states.lock().unwrap()["broken"].clone();
        let common = rooms.room_common_state("broken").unwrap();
        rooms
            .room_common_state("stopped")
            .unwrap()
            .lock()
            .unwrap()
            .request_stop();
        if poison_common {
            poison(&common);
        } else {
            poison(&broken);
        }
        let mut dispatch = Dispatch::default();
        let result = catch_unwind(AssertUnwindSafe(|| {
            handler.after_common_request(
                &mut rooms,
                11,
                &ClientRequest {
                    route: Routes::SETTING as i32,
                    data: serde_json::json!({}),
                },
                &mut dispatch,
            )
        }));
        assert!(
            result.is_ok(),
            "common hook must continue cleaning other rooms"
        );
        assert!(!handler.states.is_poisoned());
        assert_eq!(handler.states.lock().unwrap().len(), 1);
        assert!(handler.states.lock().unwrap().contains_key("healthy"));
        assert!(dispatch.messages.iter().any(|message| message.recipient == 21 && matches!(
            &message.payload, OutboundPayload::Event(event) if event.code == WsCode::GAME_OVER as i32
        )));
        start_room(&mut handler, &mut rooms, "next", 31);
    }
}

fn poison<T>(mutex: &std::sync::Mutex<T>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("injected room failure");
    }));
}

fn start_room(handler: &mut WhoIsLandlordHandler, rooms: &mut RoomService, key: &str, first: u64) {
    for session in first..first + 3 {
        let request = ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({"name": format!("p{session}"), "password": key,
                "game_id": GameId::WHO_IS_LANDLORD as i32}),
        };
        rooms
            .handle_common_request(session, &request, GameId::WHO_IS_LANDLORD, || {
                (GameSettings::new(3, 3), HashMap::new())
            })
            .unwrap();
    }
    let dispatch = handler.start(rooms, first);
    assert!(dispatch.messages.iter().any(|message| matches!(&message.payload,
        OutboundPayload::Response(RequestResponse::WithoutData(reply))
            if reply.route == Routes::START as i32 && reply.code as i32 == WsResponseCode::OK as i32
    )), "healthy room must start: {dispatch:?}");
    assert!(handler.states.lock().unwrap().contains_key(key));
}

fn assert_pruning_isolates_poison(poison_common: bool) {
    let mut handler = WhoIsLandlordHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "broken", 1);
    start_room(&mut handler, &mut rooms, "healthy", 11);
    start_room(&mut handler, &mut rooms, "stopped", 21);
    let broken = handler.states.lock().unwrap()["broken"].clone();
    let broken_common = rooms.room_common_state("broken").unwrap();
    let healthy = handler.states.lock().unwrap()["healthy"].clone();
    rooms
        .room_common_state("stopped")
        .unwrap()
        .lock()
        .unwrap()
        .request_stop();
    if poison_common {
        poison(&broken_common);
    } else {
        poison(&broken);
    }
    let result = catch_unwind(AssertUnwindSafe(|| handler.prune(&rooms)));
    assert!(
        result.is_ok(),
        "one poisoned room must not interrupt cleanup"
    );
    assert!(!handler.states.is_poisoned());
    {
        let states = handler.states.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert!(Arc::ptr_eq(&states["healthy"], &healthy));
    }
    assert_eq!(broken.is_poisoned(), !poison_common);
    assert_eq!(broken_common.is_poisoned(), poison_common);
    start_room(&mut handler, &mut rooms, "next", 31);
    handler.prune(&rooms);
    assert_eq!(handler.states.lock().unwrap().len(), 2);
}

#[test]
fn pruning_poisoned_game_preserves_other_rooms_and_new_starts() {
    assert_pruning_isolates_poison(false);
}

#[test]
fn pruning_poisoned_common_preserves_other_rooms_without_clearing_poison() {
    assert_pruning_isolates_poison(true);
}

struct PanickingCommon;
impl ws_common::GameState for PanickingCommon {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<ws_common::CommonGameState>> {
        panic!("injected common state callback failure");
    }
}

#[test]
fn pruning_callback_failure_does_not_poison_registry_or_block_healthy_room() {
    let mut handler = WhoIsLandlordHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "broken", 1);
    start_room(&mut handler, &mut rooms, "healthy", 11);
    rooms.set_room_game_state("broken", Box::new(PanickingCommon));
    let result = catch_unwind(AssertUnwindSafe(|| handler.prune(&rooms)));
    assert!(
        result.is_ok(),
        "game callbacks must not interrupt other room cleanup"
    );
    assert!(!handler.states.is_poisoned());
    let states = handler.states.lock().unwrap();
    assert!(!states.contains_key("broken"));
    assert!(states.contains_key("healthy"));
    drop(states);
    start_room(&mut handler, &mut rooms, "next", 21);
}
