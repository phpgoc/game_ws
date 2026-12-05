use super::*;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Mutex as StdMutex,
};
use ws_common::CommonGameState;

fn state() -> LoopStateHandle {
    Arc::new(StdMutex::new(LandlordLoopState::new(Arc::new(
        StdMutex::new(CommonGameState::new()),
    ))))
}

fn poison<T>(mutex: &StdMutex<T>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("injected game failure");
    }));
}

fn assert_pruning_isolates_poison(poison_common: bool) {
    let mut handler = LandlordGameHandler::default();
    let broken = state();
    let broken_common = broken.lock().unwrap().base.clone();
    let healthy = state();
    let stopped = state();
    stopped.lock().unwrap().base.lock().unwrap().request_stop();
    handler.loop_states.lock().unwrap().extend([
        ("broken".to_owned(), broken.clone()),
        ("healthy".to_owned(), healthy.clone()),
        ("stopped".to_owned(), stopped),
    ]);
    if poison_common {
        poison(&broken_common);
    } else {
        poison(&broken);
    }
    let result = catch_unwind(AssertUnwindSafe(|| handler.prune_stopped_loop_states()));
    assert!(
        result.is_ok(),
        "one poisoned game must not unwind through registry cleanup"
    );
    assert!(!handler.loop_states.is_poisoned());
    {
        let states = handler.loop_states.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert!(Arc::ptr_eq(&states["healthy"], &healthy));
    }
    assert_eq!(broken.is_poisoned(), !poison_common);
    assert_eq!(broken_common.is_poisoned(), poison_common);
    let mut rooms = RoomService::default();
    for id in 1..=3 {
        rooms.handle_common_request(id, &ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({ "name": format!("p{id}"), "password": "next", "game_id": GameId::LANDLORD as i32 }),
        }, GameId::LANDLORD, build_landlord_settings).unwrap();
    }
    let dispatch = handler.handle_start(&mut rooms, 1);
    assert!(dispatch.messages.iter().any(|message| matches!(&message.payload,
        OutboundPayload::Response(RequestResponse::WithoutData(response))
        if response.route == Routes::START as i32 && matches!(response.code, WsResponseCode::OK)
    )), "healthy room can start after failed room is pruned");
    handler.prune_stopped_loop_states();
    assert!(handler.loop_states.lock().unwrap().contains_key("next"));
}

#[test]
fn pruning_poisoned_game_does_not_poison_the_shared_registry_or_block_other_starts() {
    assert_pruning_isolates_poison(false);
}

#[test]
fn pruning_poisoned_common_state_preserves_healthy_entries_and_does_not_clear_poison() {
    assert_pruning_isolates_poison(true);
}

fn start_room(handler: &mut LandlordGameHandler, rooms: &mut RoomService, key: &str, first: u64) {
    for session in first..first + 3 {
        rooms
            .handle_common_request(
                session,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: serde_json::json!({"name": format!("p{session}"), "password": key,
                "game_id": GameId::LANDLORD as i32}),
                },
                GameId::LANDLORD,
                build_landlord_settings,
            )
            .unwrap();
    }
    let dispatch = handler.handle_start(rooms, first);
    assert!(dispatch.messages.iter().any(|message| matches!(&message.payload,
        OutboundPayload::Response(RequestResponse::WithoutData(reply))
            if reply.route == Routes::START as i32 && reply.code as i32 == WsResponseCode::OK as i32
    )), "room must start: {dispatch:?}");
}

#[test]
fn current_state_lookup_isolates_poisoned_old_instances_and_allows_new_starts() {
    for poison_common in [false, true] {
        let mut handler = LandlordGameHandler::default();
        let mut rooms = RoomService::default();
        start_room(&mut handler, &mut rooms, "reused", 1);
        let old = handler.loop_state("reused").unwrap();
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
            handler.current_loop_state(&rooms, "reused")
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
            .loop_states
            .lock()
            .unwrap()
            .insert("reused".into(), old.clone());
        rooms.set_room_game_state(
            "reused",
            Box::new(LandlordGameState::from_loop_state(old.clone())),
        );
        assert!(
            catch_unwind(AssertUnwindSafe(
                || handler.current_loop_state(&rooms, "reused")
            ))
            .is_err()
        );
        assert!(catch_unwind(AssertUnwindSafe(|| handler.handle_start(&mut rooms, 1))).is_err());
        assert!(!handler.loop_states.is_poisoned());

        // handle_start also has to ignore the stale poisoned instance before cleanup runs.
        rooms.set_room_game_state(
            "reused",
            Box::new(ws_common::SharedGameState::from_common(current.clone())),
        );
        handler
            .loop_states
            .lock()
            .unwrap()
            .insert("reused".into(), old.clone());
        let started = catch_unwind(AssertUnwindSafe(|| handler.handle_start(&mut rooms, 1)));
        assert!(
            started.is_ok(),
            "old poisoned state must not block a fresh handle_start"
        );
        let dispatch = started.unwrap();
        assert!(dispatch.messages.iter().any(|message| matches!(&message.payload,
            OutboundPayload::Response(RequestResponse::WithoutData(reply))
                if reply.route == Routes::START as i32 && reply.code as i32 == WsResponseCode::OK as i32
        )), "fresh room must start: {dispatch:?}");
        assert!(!Arc::ptr_eq(
            &handler.loop_states.lock().unwrap()["reused"],
            &old
        ));
        assert!(old.is_poisoned() || old_common.is_poisoned());
        assert_eq!(rooms.room_identity("reused"), Some(identity));
        assert!(!handler.loop_states.is_poisoned());
    }
}
