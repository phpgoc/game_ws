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
