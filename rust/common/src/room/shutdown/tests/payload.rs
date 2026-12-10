use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn contained<T>(result: std::thread::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(payload) => {
            // 旧实现会把析构异常带到这里；保留载荷以安全报告断言失败。
            std::mem::forget(payload);
            None
        }
    }
}

struct DropPanic {
    dropped: Arc<AtomicUsize>,
    nested_dropped: Arc<AtomicUsize>,
    recursive: bool,
}

impl Drop for DropPanic {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
        if self.recursive {
            std::panic::panic_any(DropPanic {
                dropped: self.nested_dropped.clone(),
                nested_dropped: self.nested_dropped.clone(),
                recursive: true,
            });
        }
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Countdown,
    Stop,
    Common,
}

struct BrokenPayload {
    common: Arc<Mutex<CommonGameState>>,
    failure: Failure,
    dropped: Arc<AtomicUsize>,
    nested_dropped: Arc<AtomicUsize>,
    stops: Arc<AtomicUsize>,
    recursive: bool,
}

impl BrokenPayload {
    fn fail(&self) -> ! {
        std::panic::panic_any(DropPanic {
            dropped: self.dropped.clone(),
            nested_dropped: self.nested_dropped.clone(),
            recursive: self.recursive,
        });
    }
}

impl GameState for BrokenPayload {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        if matches!(self.failure, Failure::Common) {
            self.fail();
        }
        self.common.clone()
    }

    fn set_turn_countdown(&mut self, seconds: u32) {
        if matches!(self.failure, Failure::Countdown) {
            self.fail();
        }
        self.common.lock().unwrap().turn_countdown = seconds;
    }

    fn request_stop(&mut self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        if matches!(self.failure, Failure::Stop | Failure::Common) {
            self.fail();
        }
        self.common.lock().unwrap().request_stop();
    }
}

fn broken(common: Arc<Mutex<CommonGameState>>, failure: Failure) -> BrokenPayload {
    BrokenPayload {
        common,
        failure,
        dropped: Arc::default(),
        nested_dropped: Arc::default(),
        stops: Arc::default(),
        recursive: true,
    }
}

#[test]
fn stop_callbacks_contain_recursive_payload_panics_and_still_apply_the_fallback() {
    for failure in [Failure::Countdown, Failure::Stop, Failure::Common] {
        let common = Arc::new(Mutex::new(CommonGameState::new()));
        common.lock().unwrap().turn_countdown = 30;
        let mut state = broken(common.clone(), failure);
        let result = catch_unwind(AssertUnwindSafe(|| stop_game_state(&mut state, true)));
        assert_eq!(
            contained(result),
            Some(false),
            "callback errors must remain contained"
        );
        assert_eq!(state.stops.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.dropped.load(Ordering::SeqCst),
            if matches!(failure, Failure::Common) {
                2
            } else {
                1
            }
        );
        assert_eq!(state.nested_dropped.load(Ordering::SeqCst), 0);
        assert!(!common.is_poisoned());
        let common = common.lock().unwrap();
        assert_eq!(common.turn_countdown, 0);
        assert_eq!(common.stop_requested, !matches!(failure, Failure::Common));
    }
}

#[test]
fn ordinary_payloads_are_dropped_once_and_successful_callbacks_still_succeed() {
    let common = Arc::new(Mutex::new(CommonGameState::new()));
    let mut state = broken(common.clone(), Failure::Stop);
    state.recursive = false;
    assert!(!stop_game_state(&mut state, false));
    assert_eq!(state.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(state.nested_dropped.load(Ordering::SeqCst), 0);
    assert!(common.lock().unwrap().stop_requested);
    let mut healthy = SharedGameState::from_common(common);
    assert!(stop_game_state(&mut healthy, true));
}

#[test]
fn stop_payload_destructor_failure_does_not_skip_session_unbinding_or_disband() {
    for failure in [Failure::Countdown, Failure::Stop] {
        let mut service = RoomService::default();
        let common = add_room(&mut service, 1, "broken");
        service
            .handle_common_request(
                2,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: serde_json::json!({
                        "name": "guest", "password": "broken",
                        "game_id": GameId::LANDLORD as i32,
                    }),
                },
                GameId::LANDLORD,
                || (GameSettings::new(1, 4), HashMap::new()),
            )
            .unwrap();
        assert_eq!(service.session_position(2), Some(1));
        let healthy = add_room(&mut service, 3, "healthy");
        common.lock().unwrap().turn_countdown = 30;
        let state = broken(common.clone(), failure);
        let dropped = state.dropped.clone();
        service.set_room_game_state("broken", Box::new(state));

        let retired = catch_unwind(AssertUnwindSafe(|| {
            service.retire_room("broken", true, None)
        }));
        let dispatch = contained(retired)
            .expect("retirement cannot escape after removing a room")
            .unwrap();
        assert!(!service.room_exists("broken"));
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(dispatch.messages.len(), 2);
        for session in [1, 2] {
            assert_eq!(service.room_key_of(session), None);
            assert_eq!(service.session_position(session), None);
            assert!(dispatch.messages.iter().any(|delivery| {
                delivery.recipient == session
                    && matches!(&delivery.payload, crate::OutboundPayload::Event(event)
                        if event.code == share_type_public::WsCode::DISBAND as i32)
            }));
        }
        assert!(common.lock().unwrap().stop_requested);
        assert_eq!(common.lock().unwrap().turn_countdown, 0);
        assert_eq!(service.room_key_of(3).as_deref(), Some("healthy"));
        assert!(!healthy.lock().unwrap().stop_requested);
    }
}

#[tokio::test]
async fn payload_destructor_failure_cannot_skip_other_rooms_or_accepted_official_work() {
    let mut service = RoomService::default();
    let mut observed = Vec::new();
    for session in 1..=8 {
        let key = format!("payload-room-{session}");
        let common = add_room(&mut service, session, &key);
        if session <= 4 {
            let state = broken(common.clone(), Failure::Stop);
            observed.push((common, state.dropped.clone(), state.nested_dropped.clone()));
            service.set_room_game_state(&key, Box::new(state));
        } else {
            observed.push((common, Arc::default(), Arc::default()));
        }
    }
    service.set_room_official_match("payload-room-1", 101, HashMap::new());
    let handle = service.room_official_match("payload-room-1").unwrap();
    let (complete, completed) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    assert!(handle.spawn_settlement(move |_| async move {
        released.await.unwrap();
        complete.send(()).unwrap();
    }));
    let closed = catch_unwind(AssertUnwindSafe(|| service.close_runtime_tasks()));
    let (tasks, failures) = contained(closed).expect("every room must be stopped before returning");
    assert_eq!(failures, 4);
    assert!(!handle.spawn_settlement::<_, ()>(|_| async {}));
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            crate::official::drain_official_tasks(tasks),
        )
        .await
        .unwrap(),
        1,
        "only the deliberately rejected post-shutdown task is counted"
    );
    completed.await.unwrap();
    for (index, (common, dropped, nested)) in observed.into_iter().enumerate() {
        assert!(common.lock().unwrap().stop_requested);
        assert_eq!(dropped.load(Ordering::SeqCst), usize::from(index < 4));
        assert_eq!(nested.load(Ordering::SeqCst), 0);
    }
}
