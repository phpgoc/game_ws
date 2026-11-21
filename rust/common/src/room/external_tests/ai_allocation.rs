use super::*;
use crate::{GameState, SessionId};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};

struct BrokenRoster {
    common: Arc<Mutex<CommonGameState>>,
    getter_panics: bool,
}
impl GameState for BrokenRoster {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        self.common.clone()
    }
    fn players(&self) -> HashMap<usize, (u64, String)> {
        assert!(
            !self.getter_panics,
            "injected unrelated roster callback failure"
        );
        self.common.lock().unwrap().players.clone()
    }
}

#[test]
fn ai_allocation_does_not_spread_another_rooms_roster_failure() {
    assert_isolated_ai_allocation(true);
}

#[test]
fn ai_allocation_does_not_spread_another_rooms_poison() {
    assert_isolated_ai_allocation(false);
}

fn assert_isolated_ai_allocation(getter_panics: bool) {
    let mut service = RoomService::with_ai_players_enabled(true);
    for (id, name, key) in [
        (1, "owner", "healthy"),
        (2, "guest", "healthy"),
        (3, "other", "other"),
        (4, "broken-owner", "broken"),
        (5, "broken-guest", "broken"),
    ] {
        join_member(&mut service, id, name, key, "fixture");
    }
    let broken = service.room_common_state("broken").unwrap();
    if !getter_panics {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = broken.lock().unwrap();
            panic!("injected unrelated poison");
        }));
    }
    service.set_room_game_state(
        "broken",
        Box::new(BrokenRoster {
            common: broken.clone(),
            getter_panics,
        }),
    );
    let result = catch_unwind(AssertUnwindSafe(|| {
        common_request(&mut service, 1, Routes::ADD_AI, json!({"count":1}))
    }));
    let dispatch = result.expect("another room's roster callback must not fail a healthy ADD_AI");
    assert!(has_response(&dispatch, Routes::ADD_AI, WsResponseCode::OK));
    assert!(service.room_exists("healthy"));
    assert!(service.room_exists("other"));
    assert!(!service.room_exists("broken"));
    for id in [4, 5] {
        assert_eq!(service.room_key_of(id), None);
        assert!(
            dispatch
                .messages
                .iter()
                .any(|delivery| delivery.recipient == id
                    && matches!(&delivery.payload,
            OutboundPayload::Event(event) if event.code == WsCode::DISBAND as i32))
        );
    }
    assert_eq!(service.room_key_of(1).as_deref(), Some("healthy"));
    assert_eq!(service.room_key_of(3).as_deref(), Some("other"));
    let healthy = service.room_common_state("healthy").unwrap();
    let healthy = healthy.lock().unwrap();
    assert_eq!(healthy.players.len(), 3);
    assert!(healthy.is_ai_position(2));
    assert!(!healthy.stop_requested);
    assert_eq!(broken.is_poisoned(), !getter_panics);
    assert!(
        broken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop_requested
    );
}

#[test]
fn ai_allocation_skips_live_sessions_and_disconnected_roster_ids_and_reserves_whole_batch() {
    let mut service = RoomService::with_ai_players_enabled(true);
    join_member(&mut service, 1, "owner", "target", "fixture");
    join_member(&mut service, 2, "other", "other", "fixture");
    service.connect(AI_SESSION_ID_BASE + 1);
    let retained = service.room_common_state("other").unwrap();
    retained
        .lock()
        .unwrap()
        .add_player(1, AI_SESSION_ID_BASE + 2, "retained");
    retained.lock().unwrap().mark_disconnected(1);
    let dispatch = common_request(&mut service, 1, Routes::ADD_AI, json!({"count":3}));
    assert!(has_response(&dispatch, Routes::ADD_AI, WsResponseCode::OK));
    let target = service.room_common_state("target").unwrap();
    let target = target.lock().unwrap();
    let ids: std::collections::HashSet<_> = target
        .players
        .iter()
        .filter(|(position, _)| **position != 0)
        .map(|(_, (id, _))| *id)
        .collect();
    assert_eq!(
        ids,
        std::collections::HashSet::from([
            AI_SESSION_ID_BASE + 3,
            AI_SESSION_ID_BASE + 4,
            AI_SESSION_ID_BASE + 5
        ])
    );
    assert!(!retained.lock().unwrap().stop_requested);
}

#[test]
fn exhausted_ai_id_space_rejects_without_mutating_roster_or_retiring_unrelated_rooms() {
    for sequence in [
        u64::MAX,
        u64::MAX - AI_SESSION_ID_BASE,
        u64::MAX - AI_SESSION_ID_BASE - 1,
    ] {
        let mut service = RoomService::with_ai_players_enabled(true);
        join_member(&mut service, 1, "owner", "target", "fixture");
        join_member(&mut service, 2, "broken-owner", "broken", "fixture");
        let broken = service.room_common_state("broken").unwrap();
        service.set_room_game_state(
            "broken",
            Box::new(BrokenRoster {
                common: broken.clone(),
                getter_panics: true,
            }),
        );
        service.next_ai_sequence = sequence;
        let dispatch = common_request(&mut service, 1, Routes::ADD_AI, json!({"count":2}));
        assert!(has_response(
            &dispatch,
            Routes::ADD_AI,
            WsResponseCode::NO_PERMISSION
        ));
        assert_eq!(
            dispatch.messages.len(),
            1,
            "no partial JOIN or lost DISBAND on ID exhaustion"
        );
        let target = service.room_common_state("target").unwrap();
        assert_eq!(target.lock().unwrap().players.len(), 1);
        assert!(!target.lock().unwrap().stop_requested);
        assert!(service.room_exists("broken"));
        assert_eq!(service.room_key_of(2).as_deref(), Some("broken"));
        assert!(!broken.lock().unwrap().stop_requested);
    }
}

struct CountRoster {
    common: Arc<Mutex<CommonGameState>>,
    reads: Arc<AtomicUsize>,
}
impl GameState for CountRoster {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        self.common.clone()
    }
    fn players(&self) -> HashMap<usize, (u64, String)> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.common.lock().unwrap().players.clone()
    }
}

#[test]
fn unrelated_roster_is_read_once_for_an_entire_ai_batch_despite_id_collisions() {
    let mut service = RoomService::with_ai_players_enabled(true);
    join_member(&mut service, 1, "owner", "target", "fixture");
    join_member(&mut service, 2, "other", "other", "fixture");
    let other = service.room_common_state("other").unwrap();
    for offset in 1..=20 {
        other
            .lock()
            .unwrap()
            .add_player(offset, AI_SESSION_ID_BASE + offset as u64, "fixture");
    }
    let reads = Arc::new(AtomicUsize::new(0));
    service.set_room_game_state(
        "other",
        Box::new(CountRoster {
            common: other,
            reads: reads.clone(),
        }),
    );
    let dispatch = common_request(&mut service, 1, Routes::ADD_AI, json!({"count":3}));
    assert!(has_response(&dispatch, Routes::ADD_AI, WsResponseCode::OK));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(service.next_ai_sequence, 23);
}

struct FailAdd(Arc<Mutex<CommonGameState>>);
impl GameState for FailAdd {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        self.0.clone()
    }
    fn add_player(&mut self, position: usize, id: SessionId, name: &str) {
        self.0.lock().unwrap().add_player(position, id, name);
        panic!("target add failed after unrelated roster scan");
    }
}

#[test]
fn target_add_failure_does_not_retire_another_room_before_its_dispatch_can_be_returned() {
    let mut service = RoomService::with_ai_players_enabled(true);
    join_member(&mut service, 1, "owner", "target", "fixture");
    join_member(&mut service, 2, "other", "broken", "fixture");
    let target = service.room_common_state("target").unwrap();
    let broken = service.room_common_state("broken").unwrap();
    service.set_room_game_state(
        "broken",
        Box::new(BrokenRoster {
            common: broken.clone(),
            getter_panics: true,
        }),
    );
    service.set_room_game_state("target", Box::new(FailAdd(target.clone())));
    assert!(
        catch_unwind(AssertUnwindSafe(|| common_request(
            &mut service,
            1,
            Routes::ADD_AI,
            json!({"count":1})
        )))
        .is_err()
    );
    assert!(service.room_exists("broken"));
    assert_eq!(service.room_key_of(2).as_deref(), Some("broken"));
    assert!(!broken.lock().unwrap().stop_requested);
    // Runtime owns retirement of the failed target; retrying with a healthy
    // target must still produce the unrelated room's DISBAND exactly once.
    let mut dispatch = Dispatch::default();
    let allocation = service.prepare_ai_session_allocation("target");
    service.finish_ai_session_allocation(allocation, &mut dispatch);
    assert_eq!(dispatch.messages.len(), 1);
    assert_eq!(dispatch.messages[0].recipient, 2);
    assert!(!service.room_exists("broken"));
}
