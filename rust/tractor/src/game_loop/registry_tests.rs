use super::{tests::running, *};
use futures_util::poll;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::oneshot;

fn snapshot(table: &Loop) -> serde_json::Value {
    let state = table.state.lock().unwrap();
    serde_json::json!({
        "table": state.snapshot(),
        "hands": state.hands,
        "countdown": state.base.lock().unwrap().turn_countdown,
    })
}

#[tokio::test]
async fn removed_registry_cannot_consume_the_current_countdown() {
    let table = running(TractorPhase::Play);
    table.state.lock().unwrap().set_turn_countdown(9);
    let before = snapshot(&table);
    let turn = automatic::Turn::capture(&table.state);
    table.states.lock().unwrap().remove(&table.key);
    let result = table.step(turn).await;
    assert!(
        matches!(result, Step::Stop),
        "removed loop must stop before ticking"
    );
    assert_eq!(snapshot(&table), before);
    assert_eq!(table.common.lock().unwrap().turn_countdown, 9);
}

#[tokio::test]
async fn removed_registry_cannot_advance_the_settlement() {
    let table = running(TractorPhase::Settlement);
    let before = snapshot(&table);
    table.states.lock().unwrap().remove(&table.key);
    assert_eq!(table.finish_settlement().await, None);
    assert_eq!(snapshot(&table), before);
}

#[tokio::test]
async fn healthy_index_removal_stops_without_clearing_the_live_room() {
    let table = running(TractorPhase::Play);
    let key = table.key.clone();
    let common = table.common.clone();
    let service = table.service.clone();
    let states = table.states.clone();
    states.lock().unwrap().remove(&key);
    let running = table.run();
    tokio::pin!(running);
    let ended = tokio::time::timeout(Duration::from_millis(100), &mut running)
        .await
        .is_ok();
    if !ended {
        common.lock().unwrap().request_stop();
        tokio::time::timeout(Duration::from_secs(2), &mut running)
            .await
            .unwrap();
    }
    assert!(ended, "removed loop must exit without requiring stop");
    assert!(Arc::ptr_eq(
        &service.lock().await.room_common_state(&key).unwrap(),
        &common
    ));
    assert!(!common.lock().unwrap().stop_requested());
    assert!(!states.lock().unwrap().contains_key(&key));
}

fn controlled() -> Loop {
    let table = running(TractorPhase::Play);
    {
        let mut state = table.state.lock().unwrap();
        state.hands = HashMap::from([
            (0, vec![1, 2, 3]),
            (1, vec![14]),
            (2, vec![27]),
            (3, vec![40]),
        ]);
        state.set_turn_countdown(9);
        let mut base = state.base.lock().unwrap();
        base.set_member_position(0, true);
        base.mark_away(0);
        base.mark_ai_takeover_position(0);
    }
    table
}

struct Release(Option<oneshot::Sender<()>>);
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

#[tokio::test]
async fn removed_registry_cancels_work_waiting_for_a_calculation_slot() {
    let table = controlled();
    let before = snapshot(&table);
    let turn = automatic::Turn::capture(&table.state).unwrap();
    let slots = Arc::new(Semaphore::new(1));
    let held = slots.clone().acquire_owned().await.unwrap();
    let invoked = Arc::new(AtomicUsize::new(0));
    let counted = invoked.clone();
    let pending = table.step_with_automatic(Some(turn), slots.clone(), move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        panic!("removed turn must never start its calculation")
    });
    tokio::pin!(pending);
    assert!(poll!(&mut pending).is_pending());
    table.states.lock().unwrap().remove(&table.key);
    tokio::time::timeout(Duration::from_secs(1), &mut pending)
        .await
        .unwrap();
    assert_eq!(invoked.load(Ordering::SeqCst), 0);
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(snapshot(&table), before);
    assert!(table.service.lock().await.room_exists(&table.key));
    drop(held);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_registry_cancels_running_calculation_before_worker_finishes() {
    let table = Arc::new(controlled());
    let before = snapshot(&table);
    let slots = Arc::new(Semaphore::new(1));
    let (entered, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let release = Release(Some(release));
    let working = table.clone();
    let calculating = slots.clone();
    let task = tokio::spawn(async move {
        working
            .step_with_automatic(
                automatic::Turn::capture(&working.state),
                calculating,
                move |_, _| {
                    entered.send(()).unwrap();
                    wait.blocking_recv().ok()?;
                    Some(automatic::Action {
                        trump: None,
                        cards: vec![3],
                    })
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    table.states.lock().unwrap().remove(&table.key);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        slots.available_permits(),
        0,
        "cancelled worker must retain its permit"
    );
    assert_eq!(snapshot(&table), before);
    drop(release);
    let _permit = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot(&table), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_registry_rejects_computed_action_waiting_for_service() {
    let table = Arc::new(controlled());
    let before = snapshot(&table);
    let replacement =
        super::super::coverage_tests::state_handle(table.common.clone(), TractorPhase::Play);
    let replacement_before = serde_json::to_value(replacement.lock().unwrap().snapshot()).unwrap();
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    table.senders.lock().await.insert(1, sender);
    let slots = Arc::new(Semaphore::new(1));
    let (entered, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let release = Release(Some(release));
    let working = table.clone();
    let calculating = slots.clone();
    let task = tokio::spawn(async move {
        working
            .step_with_automatic(
                automatic::Turn::capture(&working.state),
                calculating,
                move |_, _| {
                    entered.send(()).unwrap();
                    wait.blocking_recv().ok()?;
                    Some(automatic::Action {
                        trump: None,
                        cards: vec![3],
                    })
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    let holding = table.service.lock().await;
    drop(release);
    let _permit = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !task.is_finished(),
        "computed result must wait for the service lock"
    );
    table
        .states
        .lock()
        .unwrap()
        .insert(table.key.clone(), replacement.clone());
    drop(holding);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot(&table), before);
    assert_eq!(
        serde_json::to_value(replacement.lock().unwrap().snapshot()).unwrap(),
        replacement_before
    );
    assert!(Arc::ptr_eq(
        &table.states.lock().unwrap()[&table.key],
        &replacement
    ));
    assert!(messages.try_recv().is_err());
    assert!(table.service.lock().await.room_exists(&table.key));
}

#[tokio::test]
async fn replaced_registry_is_preserved_when_the_old_loop_cleans_up() {
    let table = controlled();
    let before = snapshot(&table);
    let replacement =
        super::super::coverage_tests::state_handle(table.common.clone(), TractorPhase::Play);
    let key = table.key.clone();
    let common = table.common.clone();
    let states = table.states.clone();
    let service = table.service.clone();
    let state = table.state.clone();
    states
        .lock()
        .unwrap()
        .insert(key.clone(), replacement.clone());
    tokio::time::timeout(Duration::from_millis(100), table.run())
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&states.lock().unwrap()[&key], &replacement));
    assert!(Arc::ptr_eq(
        &service.lock().await.room_common_state(&key).unwrap(),
        &common
    ));
    let state = state.lock().unwrap();
    assert_eq!(
        serde_json::json!({"table": state.snapshot(), "hands": state.hands,
        "countdown": state.base.lock().unwrap().turn_countdown}),
        before
    );
}

#[path = "registry_tests/failure.rs"]
mod failure;

#[tokio::test]
async fn replaced_common_still_removes_only_the_old_registry_entry() {
    let table = running(TractorPhase::Play);
    let states = table.states.clone();
    let key = table.key.clone();
    let service = table.service.clone();
    let before = snapshot(&table);
    let old = table.state.clone();
    let replacement = service
        .lock()
        .await
        .reset_room_common_state_for_new_game(&key)
        .unwrap();
    tokio::time::timeout(Duration::from_millis(100), table.run())
        .await
        .unwrap();
    assert!(!states.lock().unwrap().contains_key(&key));
    assert!(Arc::ptr_eq(
        &service.lock().await.room_common_state(&key).unwrap(),
        &replacement
    ));
    let state = old.lock().unwrap();
    assert_eq!(
        serde_json::json!({"table": state.snapshot(), "hands": state.hands,
        "countdown": state.base.lock().unwrap().turn_countdown}),
        before
    );
}
