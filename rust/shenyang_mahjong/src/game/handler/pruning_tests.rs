use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

struct ReplacingCommon {
    registry: LoopStateRegistry,
    replacement: LoopStateHandle,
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
    let mut handler = ShenyangMahjongGameHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "old", 1);
    start_room(&mut handler, &mut rooms, "replacement", 11);
    let old_common = rooms.room_common_state("old").unwrap();
    old_common.lock().unwrap().request_stop();
    let common = rooms.room_common_state("replacement").unwrap();
    let replacement = handler.loop_states.lock().unwrap()["replacement"].clone();
    rooms.set_room_game_state(
        "old",
        Box::new(ReplacingCommon {
            registry: handler.loop_states.clone(),
            replacement: replacement.clone(),
            common: common.clone(),
        }),
    );
    handler.prune_stopped_loop_states(&mut rooms);
    assert!(Arc::ptr_eq(
        &handler.loop_states.lock().unwrap()["old"],
        &replacement
    ));
    assert!(Arc::ptr_eq(
        &rooms.room_common_state("old").unwrap(),
        &common
    ));
    assert!(!old_common.is_poisoned());
}

struct PanickingCommon;
impl ws_common::GameState for PanickingCommon {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<ws_common::CommonGameState>> {
        panic!("injected stopped room callback failure");
    }
}

#[test]
fn pruning_stopped_room_callback_failure_does_not_interrupt_other_rooms() {
    let mut handler = ShenyangMahjongGameHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "broken", 1);
    start_room(&mut handler, &mut rooms, "healthy", 11);
    start_room(&mut handler, &mut rooms, "stopped", 21);
    rooms
        .room_common_state("broken")
        .unwrap()
        .lock()
        .unwrap()
        .request_stop();
    rooms
        .room_common_state("stopped")
        .unwrap()
        .lock()
        .unwrap()
        .request_stop();
    rooms.set_room_game_state("broken", Box::new(PanickingCommon));
    let result = catch_unwind(AssertUnwindSafe(|| {
        handler.prune_stopped_loop_states(&mut rooms)
    }));
    assert!(result.is_ok());
    assert!(!handler.loop_states.is_poisoned());
    assert_eq!(handler.loop_states.lock().unwrap().len(), 1);
    assert!(handler.loop_states.lock().unwrap().contains_key("healthy"));
    start_room(&mut handler, &mut rooms, "next", 31);
}

fn poison<T>(mutex: &std::sync::Mutex<T>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("injected room failure");
    }));
}

fn start_room(
    handler: &mut ShenyangMahjongGameHandler,
    rooms: &mut RoomService,
    key: &str,
    first: u64,
) {
    for session in first..first + 4 {
        let request = ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({"name": format!("p{session}"), "password": key,
                "game_id": GameId::SHENYANG_MAHJONG as i32}),
        };
        rooms
            .handle_common_request(
                session,
                &request,
                GameId::SHENYANG_MAHJONG,
                crate::game_setting::build_shenyang_mahjong_settings,
            )
            .unwrap();
    }
    let dispatch = handler.handle_start(rooms, first);
    assert!(dispatch.messages.iter().any(|message| matches!(&message.payload,
        OutboundPayload::Response(RequestResponse::WithoutData(reply))
            if reply.route == Routes::START as i32 && reply.code as i32 == WsResponseCode::OK as i32
    )), "healthy room must start: {dispatch:?}");
    assert!(handler.loop_states.lock().unwrap().contains_key(key));
}

fn assert_pruning_isolates_poison(poison_common: bool) {
    let mut handler = ShenyangMahjongGameHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "broken", 1);
    start_room(&mut handler, &mut rooms, "healthy", 11);
    start_room(&mut handler, &mut rooms, "stopped", 21);
    let broken = handler.loop_states.lock().unwrap()["broken"].clone();
    let broken_common = rooms.room_common_state("broken").unwrap();
    let healthy = handler.loop_states.lock().unwrap()["healthy"].clone();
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
    let result = catch_unwind(AssertUnwindSafe(|| {
        handler.prune_stopped_loop_states(&mut rooms)
    }));
    assert!(
        result.is_ok(),
        "one poisoned room must not interrupt cleanup"
    );
    assert!(!handler.loop_states.is_poisoned());
    {
        let states = handler.loop_states.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert!(Arc::ptr_eq(&states["healthy"], &healthy));
    }
    assert_eq!(broken.is_poisoned(), !poison_common);
    assert_eq!(broken_common.is_poisoned(), poison_common);
    start_room(&mut handler, &mut rooms, "next", 31);
    handler.prune_stopped_loop_states(&mut rooms);
    assert_eq!(handler.loop_states.lock().unwrap().len(), 2);
}

#[test]
fn pruning_poisoned_game_preserves_other_rooms_and_new_starts() {
    assert_pruning_isolates_poison(false);
}

#[test]
fn pruning_poisoned_common_preserves_other_rooms_without_clearing_poison() {
    assert_pruning_isolates_poison(true);
}
