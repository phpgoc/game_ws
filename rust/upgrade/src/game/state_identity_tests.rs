use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

fn poison<T>(mutex: &std::sync::Mutex<T>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("injected room failure");
    }));
}

fn start_room(handler: &mut UpgradeGameHandler, rooms: &mut RoomService, key: &str, first: u64) {
    for session in first..first + 4 {
        rooms
            .handle_common_request(
                session,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: serde_json::json!({"name": format!("p{session}"), "password": key,
                "game_id": GameId::UPGRADE as i32}),
                },
                GameId::UPGRADE,
                build_upgrade_settings,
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
        let mut handler = UpgradeGameHandler::default();
        let mut rooms = RoomService::default();
        start_room(&mut handler, &mut rooms, "reused", 1);
        let old = handler.state("reused").unwrap();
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
        let result = catch_unwind(AssertUnwindSafe(|| handler.current_state(&rooms, "reused")));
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
        rooms.set_room_game_state(
            "reused",
            Box::new(UpgradeGameStateHandle { inner: old.clone() }),
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| handler.current_state(&rooms, "reused"))).is_err()
        );
        assert!(catch_unwind(AssertUnwindSafe(|| handler.handle_start(&mut rooms, 1))).is_err());
        assert!(!handler.states.is_poisoned());

        // handle_start also has to ignore the stale poisoned instance before cleanup runs.
        rooms.set_room_game_state(
            "reused",
            Box::new(ws_common::SharedGameState::from_common(current.clone())),
        );
        handler
            .states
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
            &handler.states.lock().unwrap()["reused"],
            &old
        ));
        assert!(old.is_poisoned() || old_common.is_poisoned());
        assert_eq!(rooms.room_identity("reused"), Some(identity));
        assert!(!handler.states.is_poisoned());
    }
}
