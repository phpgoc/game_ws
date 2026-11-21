use super::*;
use crate::GameState;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[derive(Clone, Copy)]
enum Failure {
    Roster,
    Mark,
    Avatar,
    OwnerStatus,
    Poisoned,
    Common,
}

struct BrokenDisconnect {
    common: Arc<Mutex<CommonGameState>>,
    failure: Failure,
}

impl GameState for BrokenDisconnect {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        assert!(
            !matches!(self.failure, Failure::Common),
            "common getter failure"
        );
        self.common.clone()
    }
    fn players(&self) -> HashMap<usize, (u64, String)> {
        assert!(!matches!(self.failure, Failure::Roster), "roster failure");
        self.common.lock().unwrap().players.clone()
    }
    fn mark_disconnected(&mut self, position: usize) {
        let mut common = self.common.lock().unwrap();
        common.mark_disconnected(position);
        assert!(!matches!(self.failure, Failure::Mark), "mark failure");
    }
    fn player_avatar(&self, position: usize) -> String {
        assert!(!matches!(self.failure, Failure::Avatar), "avatar failure");
        self.common.lock().unwrap().player_avatar(position)
    }
    fn is_disconnected(&self, position: usize) -> bool {
        assert!(
            !matches!(self.failure, Failure::OwnerStatus),
            "owner status failure"
        );
        self.common.lock().unwrap().is_disconnected(position)
    }
}

fn assert_disconnect_retires_room(failure: Failure) {
    let mut service = RoomService::default();
    for (id, name, key) in [
        (1, "owner", "broken"),
        (2, "guest", "broken"),
        (3, "other", "healthy"),
    ] {
        join_member(&mut service, id, name, key, "fixture-session");
    }
    let common = service.room_common_state("broken").unwrap();
    service.set_room_game_state(
        "broken",
        Box::new(BrokenDisconnect {
            common: common.clone(),
            failure,
        }),
    );
    if matches!(failure, Failure::Poisoned) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = common.lock().unwrap();
            panic!("poisoned game state");
        }));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        service.disconnect_with_cleanup_grace(1)
    }));
    assert!(
        result.is_ok(),
        "disconnect cleanup must isolate game callback panics"
    );
    let (dispatch, token) = result.unwrap();
    assert!(token.is_none(), "failed room is retired immediately");
    assert!(!service.sessions.contains_key(&1));
    assert!(!service.room_exists("broken"));
    assert_eq!(service.room_key_of(2), None);
    assert_eq!(service.session_position(2), None);
    assert!(service.sessions[&2].official_session_id.is_none());
    assert_eq!(service.room_key_of(3).as_deref(), Some("healthy"));
    assert_eq!(
        dispatch.messages.len(),
        1,
        "discard any partial inactive event"
    );
    assert_eq!(dispatch.messages[0].recipient, 2);
    let OutboundPayload::Event(event) = &dispatch.messages[0].payload else {
        panic!("event")
    };
    assert_eq!(event.code, WsCode::DISBAND as i32);
    if !matches!(failure, Failure::Common) {
        let common = common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(common.stop_requested);
        assert_eq!(common.turn_countdown, 0);
    }
    assert_eq!(
        common.is_poisoned(),
        matches!(failure, Failure::Poisoned | Failure::Mark)
    );
    join_member(&mut service, 2, "guest", "broken", "new-fixture");
    assert_eq!(service.session_position(2), Some(0));
}

#[test]
fn roster_failure_during_disconnect_retires_only_affected_room() {
    assert_disconnect_retires_room(Failure::Roster);
}
#[test]
fn partial_disconnect_mutation_does_not_preserve_poisoned_room() {
    assert_disconnect_retires_room(Failure::Mark);
}
#[test]
fn event_metadata_failure_still_unbinds_and_notifies_peers() {
    assert_disconnect_retires_room(Failure::Avatar);
}
#[test]
fn cleanup_token_callback_failure_discards_partial_events_and_retires_room() {
    assert_disconnect_retires_room(Failure::OwnerStatus);
}
#[test]
fn preexisting_poison_does_not_leave_a_room_without_cleanup() {
    assert_disconnect_retires_room(Failure::Poisoned);
}
#[test]
fn broken_common_getter_cannot_skip_session_unbinding() {
    assert_disconnect_retires_room(Failure::Common);
}

#[tokio::test]
async fn failing_peer_disconnect_cancels_existing_owner_timer_and_invalidates_its_token() {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", "timed", "owner-fixture");
    join_member(&mut service, 2, "guest", "timed", "guest-fixture");
    let common = service.room_common_state("timed").unwrap();
    let token = service.disconnect_with_cleanup_grace(1).1.unwrap();
    let timer = tokio::spawn(std::future::pending::<()>());
    service.track_cleanup_task(&token, timer.abort_handle());
    service.set_room_game_state(
        "timed",
        Box::new(BrokenDisconnect {
            common,
            failure: Failure::Mark,
        }),
    );
    let (dispatch, next) = service.disconnect_with_cleanup_grace(2);
    assert!(dispatch.messages.is_empty());
    assert!(next.is_none());
    assert!(!service.room_exists("timed"));
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), timer)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );
    join_member(&mut service, 3, "new-owner", "timed", "new-fixture");
    assert!(service.complete_scheduled_cleanup(token).is_none());
    assert_eq!(service.room_key_of(3).as_deref(), Some("timed"));
}
