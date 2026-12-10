use super::*;
use crate::GameState;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

struct RecursivePayload {
    dropped: Arc<AtomicUsize>,
    nested: bool,
}

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        // 低位记录原载荷，高位记录本不该被析构的二次载荷。
        self.dropped
            .fetch_add(if self.nested { 100 } else { 1 }, Ordering::SeqCst);
        std::panic::panic_any(Self {
            dropped: self.dropped.clone(),
            nested: true,
        });
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Roster,
    Disconnect,
    Avatar,
    OwnerStatus,
    Remove,
    Countdown,
    Stop,
}

struct BrokenCallback {
    common: Arc<Mutex<CommonGameState>>,
    failure: Failure,
    dropped: Arc<AtomicUsize>,
}

impl BrokenCallback {
    fn fail(&self) -> ! {
        std::panic::panic_any(RecursivePayload {
            dropped: self.dropped.clone(),
            nested: false,
        });
    }
}

impl GameState for BrokenCallback {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        self.common.clone()
    }
    fn players(&self) -> HashMap<usize, (u64, String)> {
        if matches!(self.failure, Failure::Roster) {
            self.fail();
        }
        self.common.lock().unwrap().players.clone()
    }
    fn mark_disconnected(&mut self, pos: usize) {
        self.common.lock().unwrap().mark_disconnected(pos);
        if matches!(self.failure, Failure::Disconnect) {
            self.fail();
        }
    }
    fn player_avatar(&self, pos: usize) -> String {
        if matches!(self.failure, Failure::Avatar) {
            self.fail();
        }
        self.common.lock().unwrap().player_avatar(pos)
    }
    fn is_disconnected(&self, pos: usize) -> bool {
        if matches!(self.failure, Failure::OwnerStatus) {
            self.fail();
        }
        self.common.lock().unwrap().is_disconnected(pos)
    }
    fn remove_player(&mut self, pos: usize) {
        self.common.lock().unwrap().remove_player(pos);
        if matches!(self.failure, Failure::Remove) {
            self.fail();
        }
    }
    fn set_turn_countdown(&mut self, seconds: u32) {
        if matches!(self.failure, Failure::Countdown) {
            self.fail();
        }
        self.common.lock().unwrap().turn_countdown = seconds;
    }
    fn request_stop(&mut self) {
        if matches!(self.failure, Failure::Stop) {
            self.fail();
        }
        self.common.lock().unwrap().request_stop();
    }
}

fn expect_contained<T>(callback: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(callback)) {
        Ok(value) => value,
        Err(payload) => {
            // 让旧版本的失败可报告，避免递归载荷在断言展开时终止整个测试进程。
            std::mem::forget(payload);
            panic!("callback payload destruction escaped the lifecycle boundary");
        }
    }
}

fn fixture() -> (RoomService, Arc<Mutex<CommonGameState>>) {
    let mut service = RoomService::with_ai_players_enabled(true);
    for (id, name, key) in [
        (1, "owner", "broken"),
        (2, "guest", "broken"),
        (3, "other", "healthy"),
    ] {
        join_member(&mut service, id, name, key, "fixture-session");
    }
    for id in [1, 2] {
        service.sessions.get_mut(&id).unwrap().official_user_id = Some(id as i32);
    }
    let common = service.room_common_state("broken").unwrap();
    common.lock().unwrap().turn_countdown = 30;
    (service, common)
}

fn install(
    service: &mut RoomService,
    common: &Arc<Mutex<CommonGameState>>,
    failure: Failure,
) -> Arc<AtomicUsize> {
    let dropped = Arc::new(AtomicUsize::new(0));
    service.set_room_game_state(
        "broken",
        Box::new(BrokenCallback {
            common: common.clone(),
            failure,
            dropped: dropped.clone(),
        }),
    );
    dropped
}

fn assert_retired(
    service: &RoomService,
    common: &Arc<Mutex<CommonGameState>>,
    dispatch: &Dispatch,
    recipients: &[u64],
) {
    assert!(!service.room_exists("broken"));
    for id in [1, 2] {
        if let Some(session) = service.sessions.get(&id) {
            assert!(session.room_key.is_none());
            assert!(session.position.is_none());
            assert!(session.official_session_id.is_none());
            assert!(session.official_user_id.is_none());
        }
    }
    let mut actual = Vec::new();
    for message in &dispatch.messages {
        if let OutboundPayload::Event(event) = &message.payload {
            assert_eq!(
                event.code,
                WsCode::DISBAND as i32,
                "partial lifecycle events must be discarded"
            );
            actual.push(message.recipient);
        }
    }
    actual.sort_unstable();
    assert_eq!(actual, recipients);
    let common = common.lock().unwrap();
    assert!(common.stop_requested);
    assert_eq!(common.turn_countdown, 0);
    assert_eq!(service.room_key_of(3).as_deref(), Some("healthy"));
    assert!(
        !service
            .room_common_state("healthy")
            .unwrap()
            .lock()
            .unwrap()
            .stop_requested
    );
}

#[test]
fn disconnect_payload_failure_discards_partial_events_and_retires_only_the_broken_room() {
    for failure in [
        Failure::Roster,
        Failure::Disconnect,
        Failure::Avatar,
        Failure::OwnerStatus,
    ] {
        let (mut service, common) = fixture();
        let dropped = install(&mut service, &common, failure);
        let (dispatch, token) = expect_contained(|| service.disconnect_with_cleanup_grace(1));
        assert!(token.is_none());
        assert!(!service.sessions.contains_key(&1));
        assert_retired(&service, &common, &dispatch, &[2]);
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            if matches!(failure, Failure::Roster) {
                2
            } else {
                1
            }
        );
        join_member(&mut service, 2, "guest", "broken", "new-fixture");
        assert_eq!(service.session_position(2), Some(0));
    }
}

#[test]
fn guest_quit_payload_failure_preserves_the_live_actor_and_notifies_peers() {
    for failure in [
        Failure::Roster,
        Failure::Remove,
        Failure::Countdown,
        Failure::Stop,
    ] {
        let (mut service, common) = fixture();
        let dropped = install(&mut service, &common, failure);
        let dispatch =
            expect_contained(|| common_request(&mut service, 2, Routes::QUIT, json!({})));
        assert!(has_response(&dispatch, Routes::QUIT, WsResponseCode::OK));
        assert_retired(&service, &common, &dispatch, &[1]);
        assert!(service.sessions.contains_key(&2));
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            if matches!(failure, Failure::Remove) {
                1
            } else {
                2
            }
        );
    }
}

#[test]
fn owner_disband_payload_failure_still_unbinds_guests_and_returns_success() {
    for failure in [Failure::Countdown, Failure::Stop] {
        let (mut service, common) = fixture();
        let dropped = install(&mut service, &common, failure);
        let dispatch =
            expect_contained(|| common_request(&mut service, 1, Routes::DISBAND, json!({})));
        assert!(has_response(&dispatch, Routes::DISBAND, WsResponseCode::OK));
        assert_retired(&service, &common, &dispatch, &[2]);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn scheduled_roster_payload_failure_unbinds_sessions_and_invalidates_the_old_timer() {
    let (mut service, common) = fixture();
    let token = service.disconnect_with_cleanup_grace(1).1.unwrap();
    let dropped = install(&mut service, &common, Failure::Roster);
    let timer = tokio::spawn(std::future::pending::<()>());
    service.track_cleanup_task(&token, timer.abort_handle());
    let dispatch =
        expect_contained(|| service.cleanup_abandoned_room_with_dispatch(token.clone())).unwrap();
    assert_retired(&service, &common, &dispatch, &[2]);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), timer)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );
    join_member(&mut service, 2, "guest", "broken", "new-fixture");
    assert!(service.complete_scheduled_cleanup(token).is_none());
    assert_eq!(service.room_key_of(2).as_deref(), Some("broken"));
}

#[test]
fn unrelated_roster_payload_failure_cannot_abort_a_healthy_ai_batch() {
    let (mut service, common) = fixture();
    let dropped = install(&mut service, &common, Failure::Roster);
    let dispatch =
        expect_contained(|| common_request(&mut service, 3, Routes::ADD_AI, json!({"count":2})));
    assert!(has_response(&dispatch, Routes::ADD_AI, WsResponseCode::OK));
    let events = Dispatch {
        messages: dispatch
            .messages
            .iter()
            .filter(|message| [1, 2].contains(&message.recipient))
            .cloned()
            .collect(),
    };
    assert_retired(&service, &common, &events, &[1, 2]);
    assert_eq!(dropped.load(Ordering::SeqCst), 2);
    let healthy = service.room_common_state("healthy").unwrap();
    let healthy = healthy.lock().unwrap();
    assert_eq!(healthy.players.len(), 3);
    assert!(healthy.is_ai_position(1) && healthy.is_ai_position(2));
}

#[test]
fn target_roster_panic_is_still_propagated_with_its_original_payload() {
    let (mut service, common) = fixture();
    let dropped = install(&mut service, &common, Failure::Roster);
    let result = catch_unwind(AssertUnwindSafe(|| {
        service.prepare_ai_session_allocation("broken")
    }));
    let payload = match result {
        Ok(_) => panic!("target failure must propagate"),
        Err(payload) => payload,
    };
    assert!(payload.is::<RecursivePayload>());
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    // 这是上层故障边界的职责；不在测试断言展开时析构递归异常。
    std::mem::forget(payload);
    assert!(service.room_exists("broken") && service.room_exists("healthy"));
}
