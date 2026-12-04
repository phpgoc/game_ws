use super::*;
use crate::{ClientRequest, CommonGameState, GameSettings, GameState, SharedGameState};
use share_type_public::{GameId, Routes};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

struct BrokenStop {
    common: Arc<Mutex<CommonGameState>>,
    broken_common: bool,
}

impl GameState for BrokenStop {
    fn request_stop(&mut self) {
        panic!("injected stop failure");
    }
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        assert!(!self.broken_common, "injected common state failure");
        self.common.clone()
    }
}

fn add_room(service: &mut RoomService, session: u64, key: &str) -> Arc<Mutex<CommonGameState>> {
    service
        .handle_common_request(
            session,
            &ClientRequest {
                route: Routes::JOIN as i32,
                data: serde_json::json!({
                    "name": "owner", "password": key, "game_id": GameId::LANDLORD as i32,
                    "session_id": "test-session",
                }),
            },
            GameId::LANDLORD,
            || (GameSettings::new(1, 4), HashMap::new()),
        )
        .unwrap();
    service.room_common_state(key).unwrap()
}

#[tokio::test]
async fn failed_room_callbacks_do_not_skip_other_rooms_and_failures_are_sorted() {
    let mut service = RoomService::default();
    let first = add_room(&mut service, 1, "z-failed");
    let second = add_room(&mut service, 2, "a-failed");
    let healthy = add_room(&mut service, 3, "healthy");
    for (key, common) in [("z-failed", first.clone()), ("a-failed", second.clone())] {
        service.set_room_game_state(
            key,
            Box::new(BrokenStop {
                common,
                broken_common: false,
            }),
        );
    }
    let (tasks, failures) = service.close_runtime_tasks();
    crate::official::drain_official_tasks(tasks).await;
    assert_eq!(failures, ["a-failed", "z-failed"]);
    for common in [first, second, healthy] {
        assert!(common.lock().unwrap().stop_requested);
    }
}

#[tokio::test]
async fn poisoned_common_state_receives_stop_flag_without_clearing_poison() {
    let mut service = RoomService::default();
    let common = add_room(&mut service, 1, "poisoned");
    service.set_room_game_state(
        "poisoned",
        Box::new(SharedGameState::from_common(common.clone())),
    );
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let mut state = common.lock().unwrap();
        state.turn_countdown = 30;
        state.paused = true;
        panic!("injected game panic while holding common state");
    }));
    let (tasks, failures) = service.close_runtime_tasks();
    crate::official::drain_official_tasks(tasks).await;
    assert_eq!(failures, ["poisoned"]);
    assert!(
        common.is_poisoned(),
        "shutdown must not mark corrupted game state reusable"
    );
    let state = common.lock().unwrap_err().into_inner();
    assert!(state.stop_requested);
    assert!(!state.paused);
    assert_eq!(state.turn_countdown, 0);
}

#[tokio::test]
async fn broken_common_state_callback_still_closes_task_admission_and_drains_official_work() {
    let mut service = RoomService::default();
    let common = add_room(&mut service, 1, "broken-common");
    service.set_room_game_state(
        "broken-common",
        Box::new(BrokenStop {
            common,
            broken_common: true,
        }),
    );
    service.set_room_official_match("broken-common", 101, HashMap::new());
    let handle = service.room_official_match("broken-common").unwrap();
    let (complete, completed) = tokio::sync::oneshot::channel();
    assert!(handle.spawn_settlement(move |_| async move {
        complete.send(()).unwrap();
    }));
    let (tasks, failures) = service.close_runtime_tasks();
    assert_eq!(failures, ["broken-common"]);
    assert!(!handle.spawn_settlement::<_, ()>(|_| async {
        panic!("closed scope accepted work");
    }));
    tokio::time::timeout(
        Duration::from_secs(2),
        crate::official::drain_official_tasks(tasks),
    )
    .await
    .unwrap();
    completed.await.unwrap();
}

#[tokio::test]
async fn stop_failure_cancels_cleanup_timer_and_finishes_pending_official_match() {
    let mut service = RoomService::default();
    let common = add_room(&mut service, 1, "timed");
    let (create, creation) = tokio::sync::oneshot::channel();
    let (finish, finished) = tokio::sync::oneshot::channel();
    service.spawn_room_official_match(
        "timed",
        |_, _| async move {
            creation.await.unwrap();
            Some((101, HashMap::new()))
        },
        move |id| async move {
            finish.send(id).unwrap();
        },
    );
    assert!(service.room_official_match("timed").is_some());
    let (_, token) = service.disconnect_with_cleanup_grace(1);
    let timer = tokio::spawn(std::future::pending::<()>());
    service.track_cleanup_task(&token.unwrap(), timer.abort_handle());
    service.set_room_game_state(
        "timed",
        Box::new(BrokenStop {
            common,
            broken_common: false,
        }),
    );
    let (tasks, failures) = service.close_runtime_tasks();
    assert_eq!(failures, ["timed"]);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), timer)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );
    create.send(()).unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        crate::official::drain_official_tasks(tasks),
    )
    .await
    .unwrap();
    assert_eq!(finished.await.unwrap(), 101);
}
