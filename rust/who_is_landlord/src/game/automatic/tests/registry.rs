use super::*;
use futures_util::poll;
use std::panic::{AssertUnwindSafe, catch_unwind};

fn poison<T>(mutex: &Mutex<T>) {
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("injected who-is-landlord state failure");
        }))
        .is_err()
    );
}

fn snapshots(fixture: &Fixture) -> Vec<WhoIsLandlordStateEvent> {
    let round = fixture.active.round.lock().unwrap();
    (0..3)
        .map(|position| round.core.state_for(position))
        .collect()
}

#[tokio::test]
async fn removed_healthy_registry_entry_stops_without_actions_or_retiring_room() {
    let fixture = Fixture::new();
    let before = snapshots(&fixture);
    fixture
        .handler
        .remove_state_if_same("primary", &fixture.active.round);
    let calculations = Arc::new(AtomicUsize::new(0));
    let counted = calculations.clone();
    let running = run_loop(
        fixture.active.clone(),
        fixture.senders.clone(),
        Arc::new(Semaphore::new(1)),
        move |turn| {
            counted.fetch_add(1, Ordering::SeqCst);
            turn.basic_action()
        },
    );
    tokio::pin!(running);
    let exited = tokio::time::timeout(Duration::from_secs(2), &mut running)
        .await
        .is_ok();
    if !exited {
        fixture.active.common.lock().unwrap().request_stop();
        tokio::time::timeout(Duration::from_secs(2), &mut running)
            .await
            .unwrap();
    }
    assert!(
        exited,
        "removed loop must exit without waiting for room stop"
    );
    assert_eq!(calculations.load(Ordering::SeqCst), 0);
    assert_eq!(snapshots(&fixture), before);
    assert!(fixture.active.service.lock().await.room_exists("primary"));
    assert!(!fixture.active.round.is_poisoned());
    assert!(!fixture.active.common.is_poisoned());
}

#[tokio::test]
async fn removed_registry_cancels_queued_calculation_without_acquiring_a_slot() {
    let fixture = Fixture::new();
    let before = snapshots(&fixture);
    let slots = Arc::new(Semaphore::new(1));
    let holding = slots.clone().acquire_owned().await.unwrap();
    let calculations = Arc::new(AtomicUsize::new(0));
    let counted = calculations.clone();
    let preparing = prepare_with(
        &fixture.active,
        fixture.turn(),
        slots.clone(),
        move |turn| {
            counted.fetch_add(1, Ordering::SeqCst);
            turn.basic_action()
        },
    );
    tokio::pin!(preparing);
    assert!(poll!(&mut preparing).is_pending());
    fixture
        .handler
        .remove_state_if_same("primary", &fixture.active.round);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut preparing)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(calculations.load(Ordering::SeqCst), 0);
    assert_eq!(snapshots(&fixture), before);
    drop(holding);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn removed_registry_cancels_running_work_before_the_worker_finishes() {
    let fixture = Fixture::new();
    let before = snapshots(&fixture);
    let slots = Arc::new(Semaphore::new(1));
    let (calculate, mut started, mut release, exited) = blocked_calculator();
    let task = tokio::spawn(run_loop(
        fixture.active.clone(),
        fixture.senders.clone(),
        slots.clone(),
        calculate,
    ));
    entered(&mut started).await;
    fixture
        .handler
        .remove_state_if_same("primary", &fixture.active.round);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        slots.available_permits(),
        0,
        "detached worker retains its permit"
    );
    assert_eq!(snapshots(&fixture), before);
    assert!(fixture.active.service.lock().await.room_exists("primary"));
    release.now();
    exited.await.unwrap();
    let _permit = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshots(&fixture), before);
}

#[tokio::test]
async fn removed_registry_rejects_prepared_action_waiting_for_service() {
    let fixture = Fixture::new();
    let before = snapshots(&fixture);
    let prepared = prepare_with(
        &fixture.active,
        fixture.turn(),
        Arc::new(Semaphore::new(1)),
        AutomaticTurn::basic_action,
    )
    .await
    .unwrap();
    let (sender, mut received, _) = ws_common::session_sender_channel(16);
    fixture.senders.lock().await.insert(1, sender);
    let holding = fixture.active.service.lock().await;
    let applying = fixture.apply(&prepared);
    tokio::pin!(applying);
    assert!(poll!(&mut applying).is_pending());
    fixture
        .handler
        .remove_state_if_same("primary", &fixture.active.round);
    drop(holding);
    assert!(!applying.await);
    assert_eq!(snapshots(&fixture), before);
    assert!(received.try_recv().is_err());
    assert!(fixture.active.service.lock().await.room_exists("primary"));
}

#[tokio::test]
async fn replacement_registry_entry_is_preserved_even_with_the_same_common_state() {
    let fixture = Fixture::new();
    let before = snapshots(&fixture);
    let replacement = Arc::new(Mutex::new(Round {
        core: Room::new(
            "replacement".into(),
            std::array::from_fn(|p| format!("new{p}")),
            &mut rand::rng(),
        ),
        settled: false,
        base: fixture.active.common.clone(),
        observed_paused: false,
        snapshot_pending: false,
        clock: Default::default(),
    }));
    let replacement_before = replacement.lock().unwrap().core.state_for(0);
    fixture
        .handler
        .states
        .lock()
        .unwrap()
        .insert("primary".into(), replacement.clone());
    tokio::time::timeout(
        Duration::from_secs(2),
        run_loop(
            fixture.active.clone(),
            fixture.senders.clone(),
            Arc::new(Semaphore::new(1)),
            |_| panic!("old registry entry cannot calculate"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(snapshots(&fixture), before);
    assert_eq!(
        replacement.lock().unwrap().core.state_for(0),
        replacement_before
    );
    assert!(Arc::ptr_eq(
        &fixture.handler.state("primary").unwrap(),
        &replacement
    ));
    assert!(fixture.active.service.lock().await.room_exists("primary"));
}

async fn pruned_poison_reaches_supervision(poison_common: bool) {
    let fixture = Fixture::new();
    let active = fixture.active.clone();
    let other = fixture.handler.state("other").unwrap();
    let other_before = other.lock().unwrap().core.state_for(0);
    let (sender, mut received, _) = ws_common::session_sender_channel(8);
    fixture.senders.lock().await.insert(2, sender);
    let (completed, exited) = oneshot::channel();
    {
        let service = active.service.lock().await;
        let guard = service.game_loop_guard("primary").unwrap();
        let running = active.clone();
        let senders = fixture.senders.clone();
        assert!(guard.spawn(
            active.service.clone(),
            fixture.senders.clone(),
            async move {
                run_loop(
                    running,
                    senders,
                    Arc::new(Semaphore::new(1)),
                    AutomaticTurn::basic_action,
                )
                .await;
                completed.send(()).ok();
            }
        ));
        if poison_common {
            poison(&active.common);
        } else {
            poison(&active.round);
        }
        fixture.handler.prune(&service);
        assert!(fixture.handler.state("primary").is_none());
        assert!(service.room_exists("primary"));
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(3), exited)
            .await
            .unwrap()
            .is_err()
    );
    let service = active.service.lock().await;
    assert!(!service.room_exists("primary"));
    for session in 1..=3 {
        assert!(service.room_key_of(session).is_none());
    }
    assert!(service.room_exists("other"));
    for session in 11..=13 {
        assert_eq!(service.room_key_of(session).as_deref(), Some("other"));
    }
    assert_eq!(other.lock().unwrap().core.state_for(0), other_before);
    assert!(!active.states.is_poisoned());
    assert!(Arc::ptr_eq(
        &fixture.handler.state("other").unwrap(),
        &other
    ));
    let frame = received
        .try_recv()
        .expect("supervisor must notify failed room");
    let event: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(event["code"], WsCode::DISBAND as i32);
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn pruned_poisoned_round_is_still_retired_by_supervision() {
    pruned_poison_reaches_supervision(false).await;
}

#[tokio::test]
async fn pruned_poisoned_common_is_still_retired_by_supervision() {
    pruned_poison_reaches_supervision(true).await;
}

#[tokio::test]
async fn stale_poisoned_loop_cannot_touch_a_fresh_match_or_its_registry() {
    for poison_common in [false, true] {
        let mut fixture = Fixture::new();
        let old = fixture.active.clone();
        let replacement = {
            let mut service = old.service.lock().await;
            service.clear_room_game_state("primary");
            fixture.handler.remove_state_if_same("primary", &old.round);
            let started = request(
                &mut fixture.handler,
                &mut service,
                1,
                Routes::START as i32,
                json!({}),
            );
            assert!(response(&started, Routes::START as i32, WsResponseCode::OK));
            fixture.handler.state("primary").unwrap()
        };
        let before = replacement.lock().unwrap().core.state_for(0);
        if poison_common {
            poison(&old.common);
        } else {
            poison(&old.round);
        }
        tokio::time::timeout(
            Duration::from_secs(2),
            run_loop(
                old,
                fixture.senders.clone(),
                Arc::new(Semaphore::new(1)),
                |_| panic!("stale match cannot calculate"),
            ),
        )
        .await
        .unwrap();
        assert!(Arc::ptr_eq(
            &fixture.handler.state("primary").unwrap(),
            &replacement
        ));
        assert_eq!(replacement.lock().unwrap().core.state_for(0), before);
        assert!(!replacement.is_poisoned());
        assert!(fixture.active.service.lock().await.room_exists("primary"));
    }
}
