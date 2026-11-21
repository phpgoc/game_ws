use super::*;
use crate::GameState;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[derive(Clone, Copy)]
enum Failure {
    Countdown,
    Stop,
    Players,
    Poisoned,
}

struct BrokenCleanup {
    common: Arc<Mutex<CommonGameState>>,
    failure: Failure,
}

impl GameState for BrokenCleanup {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        self.common.clone()
    }

    fn set_turn_countdown(&mut self, seconds: u32) {
        assert!(
            !matches!(self.failure, Failure::Countdown),
            "countdown failure"
        );
        self.common.lock().unwrap().turn_countdown = seconds;
    }

    fn request_stop(&mut self) {
        let mut common = self.common.lock().unwrap();
        assert!(!matches!(self.failure, Failure::Stop), "stop failure");
        common.request_stop();
    }

    fn players(&self) -> HashMap<usize, (u64, String)> {
        assert!(!matches!(self.failure, Failure::Players), "roster failure");
        self.common.lock().unwrap().players.clone()
    }
}

fn assert_cleanup_survives(failure: Failure) {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", "broken", "owner-session");
    join_member(&mut service, 2, "guest", "broken", "guest-session");
    join_member(&mut service, 3, "other", "healthy", "other-session");
    service.sessions.get_mut(&2).unwrap().official_user_id = Some(42);
    let common = service.room_common_state("broken").unwrap();
    let token = service.disconnect_with_cleanup_grace(1).1.unwrap();
    service.set_room_game_state(
        "broken",
        Box::new(BrokenCleanup {
            common: common.clone(),
            failure,
        }),
    );
    common.lock().unwrap().turn_countdown = 30;
    if matches!(failure, Failure::Poisoned) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = common.lock().unwrap();
            panic!("poison before cleanup");
        }));
    }
    let cleanup = catch_unwind(AssertUnwindSafe(|| {
        service.complete_scheduled_cleanup(token.clone())
    }));
    assert!(
        cleanup.is_ok(),
        "game callback must not unwind past room cleanup"
    );
    let dispatch = cleanup
        .unwrap()
        .expect("current cleanup produces a dispatch");
    assert!(!service.room_exists("broken"));
    assert_eq!(service.room_key_of(2), None);
    assert_eq!(service.session_position(2), None);
    let guest = &service.sessions[&2];
    assert!(guest.official_session_id.is_none());
    assert!(guest.official_user_id.is_none());
    assert_eq!(service.room_key_of(3).as_deref(), Some("healthy"));
    assert_eq!(dispatch.messages.len(), 1);
    assert_eq!(dispatch.messages[0].recipient, 2);
    let OutboundPayload::Event(event) = &dispatch.messages[0].payload else {
        panic!("expected DISBAND")
    };
    assert_eq!(event.code, WsCode::DISBAND as i32);
    let poisoned = matches!(failure, Failure::Stop | Failure::Poisoned);
    assert_eq!(
        common.is_poisoned(),
        poisoned,
        "cleanup must preserve poisoned state"
    );
    let state = common
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(state.stop_requested);
    assert_eq!(state.turn_countdown, 0);
    drop(state);
    assert_eq!(
        common.is_poisoned(),
        poisoned,
        "cleanup must not clear poison"
    );
    join_member(&mut service, 2, "guest", "broken", "new-session");
    assert!(service.complete_scheduled_cleanup(token).is_none());
    assert_eq!(service.room_key_of(2).as_deref(), Some("broken"));
}

#[test]
fn countdown_panic_does_not_leave_room_members_bound_to_removed_room() {
    assert_cleanup_survives(Failure::Countdown);
}

#[test]
fn stop_panic_does_not_skip_disband_or_stop_fallback() {
    assert_cleanup_survives(Failure::Stop);
}

#[test]
fn roster_panic_does_not_skip_session_cleanup_or_disband() {
    assert_cleanup_survives(Failure::Players);
}

#[test]
fn poisoned_state_is_retired_without_clearing_poison_or_blocking_room_reuse() {
    assert_cleanup_survives(Failure::Poisoned);
}
