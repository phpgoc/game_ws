use super::*;
use tokio::sync::{Semaphore, oneshot};

type State = Arc<std::sync::Mutex<LandlordLoopState>>;

struct Release(Option<oneshot::Sender<()>>);
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

fn ai_state(state: &State) {
    let mut state = state.lock().unwrap();
    state.generate_card_with_seed(709_204);
    state.phase = LandlordPhase::Play;
    state.current_position = 0;
    state.landlord_position = Some(0);
    state.hands = HashMap::from([(0, vec![1, 2]), (1, vec![3, 4]), (2, vec![5, 6])]);
    state.set_action_received(false);
    state.base.lock().unwrap().mark_ai_takeover_position(0);
}

#[tokio::test]
async fn removed_registry_cancels_queued_calculation_without_starting_the_worker() {
    let (service, state, states) = super::super::coverage_tests::loop_room();
    ai_state(&state);
    let before = facts(&state);
    let identity = LoopIdentity::new("room", &state, &states);
    let slots = Arc::new(Semaphore::new(1));
    let held = slots.clone().acquire_owned().await.unwrap();
    let pending = ai_decision::prepare_with_live(
        &state,
        slots.clone(),
        |_| panic!("unregistered work must never start"),
        || identity.is_live(&service),
    );
    tokio::pin!(pending);
    assert!(poll!(&mut pending).is_pending());
    states.lock().unwrap().remove("room");
    assert!(
        timeout(Duration::from_secs(1), &mut pending)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(facts(&state), before);
    drop(held);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_registry_cancels_running_calculation_before_worker_release() {
    let (service, state, states) = super::super::coverage_tests::loop_room();
    ai_state(&state);
    let before = facts(&state);
    let identity = LoopIdentity::new("room", &state, &states);
    let slots = Arc::new(Semaphore::new(1));
    let (entered, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let release = Release(Some(release));
    let task = {
        let state = state.clone();
        let service = service.clone();
        let slots = slots.clone();
        tokio::spawn(async move {
            ai_decision::prepare_with_live(
                &state,
                slots,
                move |_| {
                    entered.send(()).unwrap();
                    wait.blocking_recv().ok();
                    (None, Some(vec![1]))
                },
                || identity.is_live(&service),
            )
            .await
        })
    };
    timeout(DEADLINE, started).await.unwrap().unwrap();
    states.lock().unwrap().remove("room");
    assert!(
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        slots.available_permits(),
        0,
        "cancelled worker still owns its permit"
    );
    assert_eq!(facts(&state), before);
    drop(release);
    let _permit = timeout(DEADLINE, slots.acquire()).await.unwrap().unwrap();
    assert_eq!(facts(&state), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_registry_rejects_the_result_waiting_for_the_service() {
    let (service, state, states) = super::super::coverage_tests::loop_room();
    ai_state(&state);
    let before = facts(&state);
    let identity = LoopIdentity::new("room", &state, &states);
    let common = state.lock().unwrap().base.clone();
    let replacement = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(common)));
    let replacement_before = facts(&replacement);
    let slots = Arc::new(Semaphore::new(1));
    let (entered, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let release = Release(Some(release));
    let task = {
        let state = state.clone();
        let service = service.clone();
        let slots = slots.clone();
        tokio::spawn(async move {
            ai_decision::prepare_with_live(
                &state,
                slots,
                move |_| {
                    entered.send(()).unwrap();
                    wait.blocking_recv().ok();
                    (None, Some(vec![1]))
                },
                || identity.is_live(&service),
            )
            .await
        })
    };
    timeout(DEADLINE, started).await.unwrap().unwrap();
    let holding = service.lock().await;
    drop(release);
    let _permit = timeout(DEADLINE, slots.acquire()).await.unwrap().unwrap();
    assert!(
        !task.is_finished(),
        "computed result waits for the room lock"
    );
    states
        .lock()
        .unwrap()
        .insert("room".into(), replacement.clone());
    drop(holding);
    assert!(timeout(DEADLINE, task).await.unwrap().unwrap().is_none());
    assert_eq!(facts(&state), before);
    assert_eq!(facts(&replacement), replacement_before);
    assert!(Arc::ptr_eq(&states.lock().unwrap()["room"], &replacement));
}

#[tokio::test]
async fn replaced_registry_discards_a_prepared_action_at_commit() {
    let (service, state, states) = super::super::coverage_tests::loop_room();
    ai_state(&state);
    let identity = LoopIdentity::new("room", &state, &states);
    let slots = Arc::new(Semaphore::new(1));
    let prepared = ai_decision::prepare_with_live(
        &state,
        slots,
        |_| (None, Some(vec![1])),
        || identity.is_live(&service),
    )
    .await
    .unwrap();
    let turn = WaitingTurn::capture(&state);
    let before = facts(&state);
    let common = state.lock().unwrap().base.clone();
    let replacement = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(common)));
    let replacement_before = facts(&replacement);
    let (sender, mut messages, _) = session_sender_channel(32);
    let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let context = AutomaticContext::new("room", &state, &service, &senders, &identity);
    let holding = service.lock().await;
    let pending = context.commit(turn, Some(prepared));
    tokio::pin!(pending);
    assert!(poll!(&mut pending).is_pending());
    states
        .lock()
        .unwrap()
        .insert("room".into(), replacement.clone());
    drop(holding);
    assert_eq!(
        timeout(DEADLINE, &mut pending).await.unwrap(),
        AutomaticStep::Stop
    );
    assert_eq!(facts(&state), before);
    assert_eq!(facts(&replacement), replacement_before);
    assert!(messages.try_recv().is_err());
}
