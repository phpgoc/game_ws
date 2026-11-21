use super::*;
use crate::GameState;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[derive(Clone, Copy)]
enum Failure {
    Roster,
    Remove,
    Countdown,
    Stop,
    Poisoned,
    Common,
}

struct BrokenDeparture {
    common: Arc<Mutex<CommonGameState>>,
    failure: Failure,
}

impl GameState for BrokenDeparture {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        assert!(
            !matches!(self.failure, Failure::Common),
            "common getter failed"
        );
        self.common.clone()
    }
    fn players(&self) -> HashMap<usize, (u64, String)> {
        assert!(!matches!(self.failure, Failure::Roster), "roster failed");
        self.common.lock().unwrap().players.clone()
    }
    fn remove_player(&mut self, position: usize) {
        let mut common = self.common.lock().unwrap();
        common.remove_player(position);
        assert!(
            !matches!(self.failure, Failure::Remove),
            "partial removal failed"
        );
    }
    fn set_turn_countdown(&mut self, seconds: u32) {
        assert!(
            !matches!(self.failure, Failure::Countdown),
            "countdown failed"
        );
        self.shared_common_state().lock().unwrap().turn_countdown = seconds;
    }
    fn request_stop(&mut self) {
        let common = self.shared_common_state();
        let mut common = common.lock().unwrap();
        assert!(!matches!(self.failure, Failure::Stop), "stop failed");
        common.request_stop();
    }
}

fn assert_departure_survives(route: Routes, actor: u64, failure: Failure) {
    let mut service = RoomService::default();
    for (id, name, key) in [
        (1, "owner", "broken"),
        (2, "guest", "broken"),
        (3, "other", "healthy"),
    ] {
        join_member(&mut service, id, name, key, "fixture");
    }
    for id in [1, 2] {
        service.sessions.get_mut(&id).unwrap().official_user_id = Some(id as i32);
    }
    let common = service.room_common_state("broken").unwrap();
    common.lock().unwrap().turn_countdown = 30;
    service.set_room_game_state(
        "broken",
        Box::new(BrokenDeparture {
            common: common.clone(),
            failure,
        }),
    );
    if matches!(failure, Failure::Poisoned) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = common.lock().unwrap();
            panic!("poison before departure");
        }));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        common_request(&mut service, actor, route, json!({}))
    }));
    assert!(
        result.is_ok(),
        "departure must not unwind after accepting the request"
    );
    let dispatch = result.unwrap();
    assert!(has_response(&dispatch, route, WsResponseCode::OK));
    assert!(
        !service.room_exists("broken"),
        "failed room must be retired"
    );
    for id in [1, 2] {
        let session = service
            .sessions
            .get(&id)
            .expect("departure keeps live connection registered");
        assert!(session.room_key.is_none());
        assert!(session.position.is_none());
        assert!(session.official_session_id.is_none());
        assert!(session.official_user_id.is_none());
    }
    assert_eq!(service.room_key_of(3).as_deref(), Some("healthy"));
    let events: Vec<_> = dispatch
        .messages
        .iter()
        .filter_map(|delivery| {
            if let OutboundPayload::Event(event) = &delivery.payload {
                Some((delivery.recipient, event))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, if actor == 1 { 2 } else { 1 });
    assert_eq!(events[0].1.code, WsCode::DISBAND as i32);
    if actor == 1 {
        assert_eq!(events[0].1.data["name"], "owner");
    }
    if !matches!(failure, Failure::Common) {
        let state = common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(state.stop_requested);
        assert_eq!(state.turn_countdown, 0);
    }
    assert_eq!(
        common.is_poisoned(),
        matches!(failure, Failure::Remove | Failure::Stop | Failure::Poisoned)
    );
    join_member(&mut service, actor, "rejoined", "broken", "new-fixture");
    assert_eq!(service.session_position(actor), Some(0));
}

#[test]
fn owner_disband_and_quit_survive_stop_callback_panics() {
    for route in [Routes::DISBAND, Routes::QUIT] {
        for failure in [Failure::Countdown, Failure::Stop] {
            assert_departure_survives(route, 1, failure);
        }
    }
}

#[test]
fn owner_disband_and_quit_do_not_depend_on_game_roster() {
    for route in [Routes::DISBAND, Routes::QUIT] {
        assert_departure_survives(route, 1, Failure::Roster);
    }
}

#[test]
fn owner_departure_retires_poisoned_or_inaccessible_state() {
    for failure in [Failure::Poisoned, Failure::Common] {
        assert_departure_survives(Routes::DISBAND, 1, failure);
    }
}

#[test]
fn guest_quit_roster_failure_preserves_actor_registration() {
    assert_departure_survives(Routes::QUIT, 2, Failure::Roster);
}

#[test]
fn guest_quit_partial_removal_retires_room_without_reusing_poison() {
    assert_departure_survives(Routes::QUIT, 2, Failure::Remove);
}

#[test]
fn guest_quit_stop_failures_unbind_and_notify_remaining_players() {
    for failure in [Failure::Countdown, Failure::Stop] {
        assert_departure_survives(Routes::QUIT, 2, failure);
    }
}

#[test]
fn guest_quit_handles_poisoned_or_inaccessible_state() {
    for failure in [Failure::Poisoned, Failure::Common] {
        assert_departure_survives(Routes::QUIT, 2, failure);
    }
}
