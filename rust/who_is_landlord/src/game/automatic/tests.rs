use super::super::tests::{request, response};
use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{mpsc, oneshot};

mod registry;

struct Fixture {
    active: ActiveRoom,
    handler: WhoIsLandlordHandler,
    senders: SessionSenders,
}

impl Fixture {
    fn new() -> Self {
        let mut handler = WhoIsLandlordHandler::default();
        let mut service = RoomService::default();
        for (key, first) in [("primary", 1), ("other", 11)] {
            for session in first..first + 3 {
                let joined = request(
                    &mut handler,
                    &mut service,
                    session,
                    Routes::JOIN as i32,
                    json!({"name":format!("p{session}"),"password":key,"game_id":12}),
                );
                assert!(response(
                    &joined,
                    Routes::JOIN as i32,
                    WsResponseCode::JOINED
                ));
            }
            let started = request(
                &mut handler,
                &mut service,
                first,
                Routes::START as i32,
                json!({}),
            );
            assert!(response(&started, Routes::START as i32, WsResponseCode::OK));
        }
        let common = service.room_common_state("primary").unwrap();
        let round = handler.state("primary").unwrap();
        let position = round.lock().unwrap().core.state_for(0).current_position as usize;
        common.lock().unwrap().away_positions.insert(position);
        round.lock().unwrap().sync_presence(&common.lock().unwrap());
        Self {
            active: ActiveRoom {
                key: "primary".into(),
                common,
                round,
                service: Arc::new(AsyncMutex::new(service)),
                states: handler.states.clone(),
            },
            handler,
            senders: Arc::default(),
        }
    }

    fn turn(&self) -> AutomaticTurn {
        self.active
            .round
            .lock()
            .unwrap()
            .core
            .prepare_automatic_turn()
            .unwrap()
    }

    async fn apply(&self, prepared: &PreparedAction) -> bool {
        apply_prepared(&self.active, prepared, &self.senders).await
    }

    async fn common_request(&mut self, session: u64, route: Routes) {
        let mut service = self.active.service.lock().await;
        let dispatch = request(
            &mut self.handler,
            &mut service,
            session,
            route as i32,
            json!({}),
        );
        if matches!(route, Routes::AWAY | Routes::BACK) {
            let code = if matches!(route, Routes::AWAY) {
                WsCode::AWAY
            } else {
                WsCode::BACK
            };
            assert!(dispatch.messages.iter().any(|message| {
                matches!(&message.payload, OutboundPayload::Event(event) if event.code == code as i32)
            }));
        } else {
            assert!(response(&dispatch, route as i32, WsResponseCode::OK));
        }
    }
}

struct Release(Option<std::sync::mpsc::Sender<()>>);
impl Release {
    fn now(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}
impl Drop for Release {
    fn drop(&mut self) {
        self.now();
    }
}

fn blocked_calculator() -> (
    impl Fn(&AutomaticTurn) -> WhoIsLandlordAction + Clone + Send + 'static,
    mpsc::UnboundedReceiver<()>,
    Release,
    oneshot::Receiver<()>,
) {
    let (started, entered) = mpsc::unbounded_channel();
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    let (finished, exited) = oneshot::channel();
    let finished = Arc::new(Mutex::new(Some(finished)));
    let calculate = move |turn: &AutomaticTurn| {
        started.send(()).unwrap();
        wait.lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let action = turn.basic_action();
        if let Some(finished) = finished.lock().unwrap().take() {
            let _ = finished.send(());
        }
        action
    };
    (calculate, entered, Release(Some(release)), exited)
}

async fn entered(receiver: &mut mpsc::UnboundedReceiver<()>) {
    tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
}

#[cfg(feature = "official")]
#[tokio::test]
async fn expired_human_turn_rejects_late_input_and_plays_once() {
    for member in [false, true] {
        let mut fixture = Fixture::new();
        let active = fixture.active.clone();
        let (position, hand) = {
            let mut round = active.round.lock().unwrap();
            let position = round.core.playing_position().unwrap();
            let mut common = active.common.lock().unwrap();
            common.clear_away_position(position);
            common.set_member_position(position, member);
            round.clock.sync(
                &common,
                Some(position),
                tokio::time::Instant::now() - Duration::from_secs(31),
            );
            (position, round.core.state_for(position).hand)
        };
        {
            let mut service = active.service.lock().await;
            let late = request(
                &mut fixture.handler,
                &mut service,
                position as u64 + 1,
                WhoIsLandlordRoutes::ACTION as i32,
                json!({"action": WhoIsLandlordAction::Play { cards: vec![hand[0]] }}),
            );
            assert!(response(
                &late,
                WhoIsLandlordRoutes::ACTION as i32,
                WsResponseCode::NOT_IN_RANGE
            ));
            assert_eq!(
                active.round.lock().unwrap().core.state_for(position).hand,
                hand
            );
        }
        let (sender, mut events, _) = ws_common::session_sender_channel(32);
        fixture
            .senders
            .lock()
            .await
            .insert(position as u64 + 1, sender);
        let slots = Arc::new(Semaphore::new(1));
        let task = tokio::spawn(run_loop(
            active.clone(),
            fixture.senders.clone(),
            slots,
            AutomaticTurn::calculate,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            let first = events.recv().await.unwrap();
            let event: serde_json::Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(event["code"], WsCode::AWAY as i32);
            assert_eq!(event["data"]["position"], position);
            assert_eq!(event["data"]["is_ai_takeover"], member);
            loop {
                let frame = events.recv().await.unwrap();
                let event: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(event["code"], WhoIsLandlordWsCode::STATE as i32);
                if event["data"]["current_position"] != position {
                    assert!(event["data"]["hand"].as_array().unwrap().len() < hand.len());
                    break;
                }
            }
        })
        .await
        .unwrap();
        active.common.lock().unwrap().request_stop();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn running_loop_keeps_other_rooms_responsive_and_stops_before_worker_finishes() {
    let mut fixture = Fixture::new();
    let active = fixture.active.clone();
    let slots = Arc::new(Semaphore::new(1));
    let (calculate, mut started, mut release, exited) = blocked_calculator();
    let loop_task = tokio::spawn(run_loop(
        active.clone(),
        Arc::default(),
        slots.clone(),
        calculate,
    ));
    entered(&mut started).await;
    assert!(
        !loop_task.is_finished(),
        "a blocking calculation must not occupy the async runtime"
    );
    assert!(active.round.try_lock().is_ok());
    assert!(active.common.try_lock().is_ok());
    {
        let mut service = tokio::time::timeout(Duration::from_secs(1), active.service.lock())
            .await
            .unwrap();
        let other = fixture.handler.state("other").unwrap();
        let position = other.lock().unwrap().core.state_for(0).current_position;
        let state = other.lock().unwrap().core.state_for(position as usize);
        let played = request(
            &mut fixture.handler,
            &mut service,
            11 + position as u64,
            WhoIsLandlordRoutes::ACTION as i32,
            json!({"action":WhoIsLandlordAction::Play { cards: vec![state.hand[0]] }}),
        );
        assert!(response(
            &played,
            WhoIsLandlordRoutes::ACTION as i32,
            WsResponseCode::OK
        ));
    }
    fixture.common_request(1, Routes::QUIT).await;
    tokio::time::timeout(Duration::from_secs(2), loop_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        slots.available_permits(),
        0,
        "detached worker still owns its slot"
    );
    assert!(fixture.handler.state("primary").is_none());
    assert!(fixture.handler.state("other").is_some());
    release.now();
    exited.await.unwrap();
}

#[tokio::test]
async fn pause_and_resume_invalidate_in_flight_work_even_when_the_observation_returns() {
    let mut fixture = Fixture::new();
    let active = fixture.active.clone();
    let turn = fixture.turn();
    let (calculate, mut started, mut release, exited) = blocked_calculator();
    let task = tokio::spawn(async move {
        prepare_with(&active, turn, Arc::new(Semaphore::new(1)), calculate).await
    });
    entered(&mut started).await;
    fixture.common_request(1, Routes::PAUSE).await;
    fixture.common_request(1, Routes::RESUME).await;
    assert!(!fixture.active.common.lock().unwrap().paused);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    release.now();
    exited.await.unwrap();
}

#[tokio::test]
async fn human_reclaims_control_and_old_work_cannot_be_applied() {
    let mut fixture = Fixture::new();
    let turn = fixture.turn();
    let old_action = turn.basic_action();
    fixture
        .common_request(turn.position as u64 + 1, Routes::BACK)
        .await;
    let prepared = PreparedAction {
        turn,
        action: old_action,
    };
    assert!(!fixture.apply(&prepared).await);
    assert!(
        fixture
            .active
            .round
            .lock()
            .unwrap()
            .core
            .prepare_automatic_turn()
            .is_none()
    );
}

#[tokio::test]
async fn application_rechecks_pause_epoch_after_calculation_has_completed() {
    let mut fixture = Fixture::new();
    let prepared = prepare_with(
        &fixture.active,
        fixture.turn(),
        Arc::new(Semaphore::new(1)),
        AutomaticTurn::basic_action,
    )
    .await
    .unwrap();
    let before = fixture
        .active
        .round
        .lock()
        .unwrap()
        .core
        .state_for(prepared.turn.position);
    fixture.common_request(1, Routes::PAUSE).await;
    fixture.common_request(1, Routes::RESUME).await;
    assert!(!fixture.apply(&prepared).await);
    let after = fixture
        .active
        .round
        .lock()
        .unwrap()
        .core
        .state_for(prepared.turn.position);
    assert_eq!(before.hand, after.hand);
    assert_eq!(before.current_position, after.current_position);
}

#[tokio::test]
async fn observing_a_disconnect_does_not_consume_the_pending_state_broadcast() {
    let fixture = Fixture::new();
    let turn = fixture.turn();
    let victim = (turn.position + 1) % 3;
    fixture
        .active
        .service
        .lock()
        .await
        .disconnect(victim as u64 + 1);
    assert!(!is_current(&fixture.active, &turn).await);
    assert!(fixture.active.round.lock().unwrap().snapshot_pending);
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    fixture
        .senders
        .lock()
        .await
        .insert(turn.position as u64 + 1, sender);
    let action = turn.basic_action();
    let acted = fixture.apply(&PreparedAction { turn, action }).await;
    assert!(!acted);
    let frame = messages.try_recv().unwrap();
    let event: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(event["code"], WhoIsLandlordWsCode::STATE as i32);
    let state: WhoIsLandlordStateEvent = serde_json::from_value(event["data"].clone()).unwrap();
    assert!(!state.players[victim].connected);
    assert!(!fixture.active.round.lock().unwrap().snapshot_pending);
}

#[cfg(feature = "official")]
#[tokio::test]
async fn changing_takeover_policy_invalidates_a_pending_basic_decision() {
    let mut fixture = Fixture::new();
    let turn = fixture.turn();
    assert!(!turn.intelligent);
    let active = fixture.active.clone();
    let position = turn.position;
    let (calculate, mut started, mut release, exited) = blocked_calculator();
    let task = tokio::spawn(async move {
        prepare_with(&active, turn, Arc::new(Semaphore::new(1)), calculate).await
    });
    entered(&mut started).await;
    fixture
        .active
        .common
        .lock()
        .unwrap()
        .ai_takeover_positions
        .insert(position);
    {
        let mut service = fixture.active.service.lock().await;
        let dispatch = request(
            &mut fixture.handler,
            &mut service,
            position as u64 + 1,
            WhoIsLandlordRoutes::ACTION as i32,
            json!({"action":WhoIsLandlordAction::SetAuto { intelligent: true }}),
        );
        assert!(response(
            &dispatch,
            WhoIsLandlordRoutes::ACTION as i32,
            WsResponseCode::OK
        ));
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert!(fixture.turn().intelligent);
    release.now();
    exited.await.unwrap();
}

#[tokio::test]
async fn new_round_rejects_the_old_lifecycle_and_preserves_the_replacement() {
    let mut fixture = Fixture::new();
    let old = fixture.active.clone();
    let (calculate, mut started, mut release, exited) = blocked_calculator();
    let task = tokio::spawn(run_loop(
        old.clone(),
        Arc::default(),
        Arc::new(Semaphore::new(1)),
        calculate,
    ));
    entered(&mut started).await;
    old.round.lock().unwrap().core.phase = WhoIsLandlordPhase::SETTLEMENT;
    fixture.common_request(1, Routes::START).await;
    let replacement = fixture.handler.state("primary").unwrap();
    let before = replacement.lock().unwrap().core.state_for(0);
    assert!(!Arc::ptr_eq(&old.round, &replacement));
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(
        &replacement,
        &fixture.handler.state("primary").unwrap()
    ));
    release.now();
    exited.await.unwrap();
    let after = replacement.lock().unwrap().core.state_for(0);
    assert_eq!(before.hand, after.hand);
    assert_eq!(before.current_position, after.current_position);
}

#[tokio::test]
async fn queued_work_is_discarded_without_running_after_control_is_reclaimed() {
    let mut fixture = Fixture::new();
    let active = fixture.active.clone();
    let turn = fixture.turn();
    let position = turn.position;
    let slots = Arc::new(Semaphore::new(1));
    let permit = slots.clone().acquire_owned().await.unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let calls = called.clone();
    let pool = slots.clone();
    let task = tokio::spawn(async move {
        prepare_with(&active, turn, pool, move |turn| {
            calls.fetch_add(1, Ordering::SeqCst);
            turn.basic_action()
        })
        .await
    });
    tokio::task::yield_now().await;
    fixture
        .common_request(position as u64 + 1, Routes::BACK)
        .await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert_eq!(called.load(Ordering::SeqCst), 0);
    drop(permit);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn cancellation_does_not_release_cpu_capacity_until_the_worker_exits() {
    let mut fixture = Fixture::new();
    let active = fixture.active.clone();
    let turn = fixture.turn();
    let slots = Arc::new(Semaphore::new(1));
    let (calculate, mut started, mut release, exited) = blocked_calculator();
    let pool = slots.clone();
    let task = tokio::spawn(async move { prepare_with(&active, turn, pool, calculate).await });
    entered(&mut started).await;
    fixture.common_request(1, Routes::PAUSE).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert_eq!(slots.available_permits(), 0);
    let (send, mut receive) = oneshot::channel();
    let pool = slots.clone();
    let second = tokio::spawn(async move {
        let permit = pool.acquire_owned().await.unwrap();
        send.send(()).unwrap();
        permit
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut receive)
            .await
            .is_err()
    );
    release.now();
    exited.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), receive)
        .await
        .unwrap()
        .unwrap();
    drop(second.await.unwrap());
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn panics_and_invalid_actions_fall_back_without_poisoning_shared_state() {
    for failure in 0..4 {
        let fixture = Fixture::new();
        let turn = fixture.turn();
        let expected = turn.basic_action();
        let prepared = prepare_with(
            &fixture.active,
            turn,
            Arc::new(Semaphore::new(1)),
            move |_| match failure {
                0 => panic!("isolated AI failure"),
                1 => WhoIsLandlordAction::SetAuto { intelligent: true },
                2 => WhoIsLandlordAction::Play {
                    cards: vec![55, 55],
                },
                _ => WhoIsLandlordAction::Pass,
            },
        )
        .await
        .unwrap();
        assert_eq!(prepared.action, expected);
        assert!(fixture.apply(&prepared).await);
        assert!(!fixture.apply(&prepared).await);
        assert!(!fixture.active.round.is_poisoned());
        assert!(!fixture.active.common.is_poisoned());
        assert!(fixture.active.service.try_lock().is_ok());
    }
}

#[tokio::test]
async fn actual_loop_delivers_presence_then_a_legal_state_and_stops_cleanly() {
    let fixture = Fixture::new();
    let turn = fixture.turn();
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders = Arc::new(AsyncMutex::new([(turn.position as u64 + 1, sender)].into()));
    let task = tokio::spawn(run_loop(
        fixture.active.clone(),
        senders,
        Arc::new(Semaphore::new(1)),
        AutomaticTurn::calculate,
    ));
    let frame = tokio::time::timeout(Duration::from_secs(3), messages.recv())
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(value["code"], WhoIsLandlordWsCode::STATE as i32);
    let state: WhoIsLandlordStateEvent = serde_json::from_value(value["data"].clone()).unwrap();
    assert_eq!(state.hand.len(), 18);
    assert!(state.players[turn.position].away);
    let frame = tokio::time::timeout(Duration::from_secs(3), messages.recv())
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(value["code"], WhoIsLandlordWsCode::STATE as i32);
    let state: WhoIsLandlordStateEvent = serde_json::from_value(value["data"].clone()).unwrap();
    assert_eq!(state.hand.len(), 17);
    fixture.active.common.lock().unwrap().stop_requested = true;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(fixture.handler.state("primary").is_none());
}

#[tokio::test]
async fn background_action_keeps_service_locked_until_its_state_is_queued() {
    let fixture = Fixture::new();
    fixture.active.round.lock().unwrap().snapshot_pending = false;
    let turn = fixture.turn();
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders: SessionSenders =
        Arc::new(AsyncMutex::new([(turn.position as u64 + 1, sender)].into()));
    let (calculate, mut started, mut release, exited) = blocked_calculator();
    let task = tokio::spawn(run_loop(
        fixture.active.clone(),
        senders.clone(),
        Arc::new(Semaphore::new(1)),
        calculate,
    ));
    entered(&mut started).await;
    let sending = senders.lock().await;
    assert!(
        fixture.active.service.try_lock().is_ok(),
        "calculation must remain outside the service lock"
    );
    release.now();
    exited.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if fixture
                .active
                .round
                .lock()
                .unwrap()
                .core
                .state_for(turn.position)
                .hand
                .len()
                == 17
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        fixture.active.round.try_lock().is_ok(),
        "no synchronous guard may cross queue waiting"
    );
    let locked = tokio::time::timeout(Duration::from_millis(40), fixture.active.service.lock())
        .await
        .is_err();
    drop(sending);
    let frame = tokio::time::timeout(Duration::from_secs(2), messages.recv())
        .await
        .unwrap()
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(state["data"]["hand"].as_array().unwrap().len(), 17);
    fixture.active.common.lock().unwrap().stop_requested = true;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        locked,
        "a newer request must wait until the older AI snapshot is queued"
    );
}

#[tokio::test]
async fn background_presence_keeps_service_locked_until_its_state_is_queued() {
    let fixture = Fixture::new();
    fixture.active.common.lock().unwrap().paused = true;
    let turn = fixture.turn();
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders: SessionSenders =
        Arc::new(AsyncMutex::new([(turn.position as u64 + 1, sender)].into()));
    let sending = senders.lock().await;
    let task = tokio::spawn(run_loop(
        fixture.active.clone(),
        senders.clone(),
        Arc::new(Semaphore::new(1)),
        AutomaticTurn::calculate,
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !fixture.active.round.lock().unwrap().snapshot_pending {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let locked = tokio::time::timeout(Duration::from_millis(40), fixture.active.service.lock())
        .await
        .is_err();
    drop(sending);
    let frame = tokio::time::timeout(Duration::from_secs(2), messages.recv())
        .await
        .unwrap()
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(state["data"]["hand"].as_array().unwrap().len(), 18);
    fixture.active.common.lock().unwrap().stop_requested = true;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        locked,
        "a newer request must wait until the older presence snapshot is queued"
    );
}

#[tokio::test]
async fn unavailable_calculation_pool_uses_the_legal_timeout_action() {
    let fixture = Fixture::new();
    let turn = fixture.turn();
    let expected = turn.timeout_action();
    assert!(turn.accepts(&expected));
    let slots = Arc::new(Semaphore::new(1));
    slots.close();
    let prepared = prepare_with(&fixture.active, turn, slots, |_| {
        panic!("calculation must not run on a closed pool")
    })
    .await
    .unwrap();
    assert_eq!(prepared.action, expected);
    assert!(fixture.apply(&prepared).await);
    assert!(!fixture.apply(&prepared).await);
}

#[test]
fn timeout_action_can_pass_a_combination_without_searching_for_a_response() {
    let fixture = Fixture::new();
    let mut turn = fixture.turn();
    turn.last_play = vec![1, 14];
    turn.last_play_position = Some((turn.position + 1) % 3);
    assert_eq!(turn.timeout_action(), WhoIsLandlordAction::Pass);
    assert!(turn.accepts(&turn.timeout_action()));
}
