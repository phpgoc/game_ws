use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

struct ReplacingCommon {
    registry: StateRegistry,
    replacement: StateHandle,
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
    let mut handler = DominoesGameHandler::default();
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
    handler.prune_stale_states(&mut rooms);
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
fn pruning_stopped_room_callback_failure_does_not_interrupt_other_rooms() {
    let mut handler = DominoesGameHandler::default();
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
    let result = catch_unwind(AssertUnwindSafe(|| handler.prune_stale_states(&mut rooms)));
    assert!(result.is_ok());
    assert!(!handler.states.is_poisoned());
    assert_eq!(handler.states.lock().unwrap().len(), 1);
    assert!(handler.states.lock().unwrap().contains_key("healthy"));
    start_room(&mut handler, &mut rooms, "next", 31);
}

fn poison<T>(mutex: &std::sync::Mutex<T>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("injected room failure");
    }));
}

fn start_room(handler: &mut DominoesGameHandler, rooms: &mut RoomService, key: &str, first: u64) {
    for session in first..first + 3 {
        let request = ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({"name": format!("p{session}"), "password": key,
                "game_id": GameId::DOMINOES as i32}),
        };
        rooms
            .handle_common_request(
                session,
                &request,
                GameId::DOMINOES,
                crate::game_setting::build_dominoes_settings,
            )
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
    let mut handler = DominoesGameHandler::default();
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
    let result = catch_unwind(AssertUnwindSafe(|| handler.prune_stale_states(&mut rooms)));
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
    handler.prune_stale_states(&mut rooms);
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
    let mut handler = DominoesGameHandler::default();
    let mut rooms = RoomService::default();
    start_room(&mut handler, &mut rooms, "broken", 1);
    start_room(&mut handler, &mut rooms, "healthy", 11);
    rooms.set_room_game_state("broken", Box::new(PanickingCommon));
    let result = catch_unwind(AssertUnwindSafe(|| handler.prune_stale_states(&mut rooms)));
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

#[test]
fn current_state_lookup_isolates_poisoned_old_instances_and_allows_new_starts() {
    for poison_common in [false, true] {
        let mut handler = DominoesGameHandler::default();
        let mut rooms = RoomService::default();
        start_room(&mut handler, &mut rooms, "reused", 1);
        let old = handler.states.lock().unwrap()["reused"].clone();
        let old_common = old.lock().unwrap().base.clone();
        let current = rooms
            .reset_room_common_state_for_new_game("reused")
            .unwrap();
        let identity = rooms.room_identity("reused").unwrap();
        let players = current.lock().unwrap().players.clone();
        if poison_common {
            poison(&old_common);
        } else {
            poison(&old);
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            handler.state_for_room(&rooms, "reused")
        }));
        assert!(
            result.is_ok(),
            "stale poisoned state must not fail a new room lookup"
        );
        assert!(result.unwrap().is_none());
        assert_eq!(old.is_poisoned(), !poison_common);
        assert_eq!(old_common.is_poisoned(), poison_common);
        assert!(!current.is_poisoned());
        assert_eq!(current.lock().unwrap().players, players);
        assert!(!current.lock().unwrap().stop_requested());
        assert_eq!(rooms.room_identity("reused"), Some(identity.clone()));

        // The current damaged instance must still fail for runtime retirement.
        handler
            .states
            .lock()
            .unwrap()
            .insert("reused".into(), old.clone());
        rooms.set_room_game_state("reused", Box::new(DominoesGameState { inner: old.clone() }));
        assert!(catch_unwind(AssertUnwindSafe(|| handler.start(&mut rooms, 1))).is_err());
        assert!(!handler.states.is_poisoned());

        // start also has to ignore the stale poisoned instance before cleanup runs.
        rooms.set_room_game_state(
            "reused",
            Box::new(ws_common::SharedGameState::from_common(current.clone())),
        );
        handler
            .states
            .lock()
            .unwrap()
            .insert("reused".into(), old.clone());
        let started = catch_unwind(AssertUnwindSafe(|| handler.start(&mut rooms, 1)));
        assert!(
            started.is_ok(),
            "old poisoned state must not block a fresh start"
        );
        let dispatch = started.unwrap();
        assert!(dispatch.messages.iter().any(|message| matches!(&message.payload,
            OutboundPayload::Response(RequestResponse::WithoutData(reply))
                if reply.route == Routes::START as i32 && reply.code as i32 == WsResponseCode::OK as i32
        )), "fresh room must start: {dispatch:?}");
        assert!(!Arc::ptr_eq(
            &handler.states.lock().unwrap()["reused"],
            &old
        ));
        assert!(old.is_poisoned() || old_common.is_poisoned());
        assert_eq!(rooms.room_identity("reused"), Some(identity));
        assert!(!handler.states.is_poisoned());
    }
}
