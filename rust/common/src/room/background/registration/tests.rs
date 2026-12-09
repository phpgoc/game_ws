use super::*;
use crate::{ClientRequest, GameSettings, RoomService};
use share_type_public::{GameId, Routes};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type State = Arc<Mutex<usize>>;
type Registry = Arc<Mutex<HashMap<String, State>>>;

fn registry() -> (Registry, State) {
    let state = Arc::new(Mutex::new(0));
    let registry = Arc::new(Mutex::new(HashMap::from([("room".into(), state.clone())])));
    (registry, state)
}

fn room() -> RoomService {
    let mut room = RoomService::default();
    room.handle_common_request(
        1,
        &ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({"name":"owner", "password":"room", "game_id":1}),
        },
        GameId::LANDLORD,
        || (GameSettings::new(1, 3), HashMap::new()),
    )
    .unwrap();
    room
}

#[tokio::test]
async fn rejected_and_unpolled_tasks_release_their_index_without_reading_the_old_state() {
    for rejected in [false, true] {
        let (registry, state) = registry();
        let _ = std::panic::catch_unwind(|| {
            let _locked = state.lock().unwrap();
            panic!("poison retired state");
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let service = Arc::new(tokio::sync::Mutex::new(room()));
        let senders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let (tasks, failures) = {
            let mut room = service.lock().await;
            let guard = room.game_loop_guard("room").unwrap();
            if rejected {
                room.reset_room_common_state_for_new_game("room").unwrap();
            }
            let registration = GameLoopRegistration::new("room".into(), &state, &registry);
            let calls = calls.clone();
            assert_eq!(
                guard.spawn(
                    service.clone(),
                    senders,
                    registration.run(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        panic!("retired loop must never start");
                    })
                ),
                !rejected
            );
            if !rejected {
                room.reset_room_common_state_for_new_game("room").unwrap();
            }
            room.close_runtime_tasks()
        };
        assert!(failures.is_empty());
        assert_eq!(crate::official::drain_official_tasks(tasks).await, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!registry.lock().unwrap().contains_key("room"));
        assert!(state.is_poisoned());
        assert!(service.lock().await.room_exists("room"));
    }
}

#[test]
fn discarding_an_unpolled_task_preserves_a_replacement_with_the_same_key() {
    let (registry, state) = registry();
    let registration = GameLoopRegistration::new("room".into(), &state, &registry);
    let task = registration.run(async { panic!("must remain unpolled") });
    let replacement = Arc::new(Mutex::new(9));
    registry
        .lock()
        .unwrap()
        .insert("room".into(), replacement.clone());
    drop(task);
    assert!(Arc::ptr_eq(&registry.lock().unwrap()["room"], &replacement));
}

#[tokio::test]
async fn completing_a_started_task_keeps_its_final_state_for_existing_cleanup() {
    let (registry, state) = registry();
    GameLoopRegistration::new("room".into(), &state, &registry)
        .run(async {
            *state.lock().unwrap() = 7;
        })
        .await;
    assert!(Arc::ptr_eq(&registry.lock().unwrap()["room"], &state));
    assert_eq!(*state.lock().unwrap(), 7);
}

#[test]
fn missing_runtime_rejection_also_returns_the_registered_state() {
    let (registry, state) = registry();
    let room = room();
    let guard = room.game_loop_guard("room").unwrap();
    let service = Arc::new(tokio::sync::Mutex::new(room));
    let senders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let pending = GameLoopRegistration::new("room".into(), &state, &registry);
    assert!(!guard.spawn(service, senders, pending.run(async {})));
    assert!(!registry.lock().unwrap().contains_key("room"));
}

#[test]
fn poisoned_registry_cleanup_removes_only_the_old_entry_and_keeps_the_poison_marker() {
    let (registry, state) = registry();
    let other = Arc::new(Mutex::new(1));
    registry
        .lock()
        .unwrap()
        .insert("other".into(), other.clone());
    let pending = GameLoopRegistration::new("room".into(), &state, &registry).run(async {});
    let _ = std::panic::catch_unwind(|| {
        let _locked = registry.lock().unwrap();
        panic!("poison registry");
    });
    drop(pending);
    assert!(registry.is_poisoned());
    let entries = registry.lock().unwrap_err().into_inner();
    assert!(!entries.contains_key("room"));
    assert!(Arc::ptr_eq(&entries["other"], &other));
}

struct DropProbe {
    registry: Weak<Mutex<HashMap<String, Arc<DropProbe>>>>,
    dropped_outside_lock: Arc<AtomicBool>,
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        let registry = self.registry.upgrade().unwrap();
        self.dropped_outside_lock
            .store(registry.try_lock().is_ok(), Ordering::SeqCst);
    }
}

#[test]
fn state_destructors_run_after_releasing_the_registry_lock() {
    let registry = Arc::new(Mutex::new(HashMap::new()));
    let dropped = Arc::new(AtomicBool::new(false));
    let state = Arc::new(DropProbe {
        registry: Arc::downgrade(&registry),
        dropped_outside_lock: dropped.clone(),
    });
    registry
        .lock()
        .unwrap()
        .insert("room".into(), state.clone());
    let pending = GameLoopRegistration::new("room".into(), &state, &registry).run(async {});
    drop(state);
    drop(pending);
    assert!(dropped.load(Ordering::SeqCst));
    assert!(registry.lock().unwrap().is_empty());
}
