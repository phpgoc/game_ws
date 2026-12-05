use super::*;
use futures_util::poll;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(2);

fn snapshot(game: &GameLoop) -> serde_json::Value {
    let state = game.state.lock().unwrap();
    let hands = state
        .hands
        .iter()
        .map(|(position, hand)| {
            (
                *position,
                hand.iter()
                    .map(|tile| (tile.id, tile.a, tile.b))
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let boneyard = state
        .boneyard
        .iter()
        .map(|tile| (tile.id, tile.a, tile.b))
        .collect::<Vec<_>>();
    serde_json::json!({
        "table": state.table_snapshot(),
        "hands": hands,
        "boneyard": boneyard,
        "countdown": state.remaining_seconds,
    })
}

#[tokio::test]
async fn removed_registry_cannot_consume_countdown() {
    let (game, mut messages) = super::automatic::table();
    let tick = {
        let mut state = game.state.lock().unwrap();
        state.remaining_seconds = 1;
        Countdown::current(&state)
    };
    let before = snapshot(&game);
    game.states.lock().unwrap().remove(&game.key);
    let step = game
        .advance(Some(tick), Arc::new(Semaphore::new(1)), |_, _, legal| {
            legal[0]
        })
        .await;
    assert!(
        matches!(step, LoopStep::Stop),
        "unregistered loop must stop"
    );
    assert_eq!(snapshot(&game), before);
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn removed_registry_cannot_run_an_automatic_action() {
    let (game, mut messages) = super::automatic::table();
    let before = snapshot(&game);
    game.states.lock().unwrap().remove(&game.key);
    let step = game
        .advance(None, Arc::new(Semaphore::new(1)), |_, _, legal| legal[0])
        .await;
    assert!(
        matches!(step, LoopStep::Stop),
        "unregistered loop must stop"
    );
    assert_eq!(snapshot(&game), before);
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn replaced_registry_cannot_run_the_old_automatic_action() {
    let (game, mut messages) = super::automatic::table();
    let before = snapshot(&game);
    let replacement = Arc::new(Mutex::new(game.state.lock().unwrap().clone()));
    let replacement_before =
        serde_json::to_value(replacement.lock().unwrap().table_snapshot()).unwrap();
    game.states
        .lock()
        .unwrap()
        .insert(game.key.clone(), replacement.clone());
    let step = game
        .advance(None, Arc::new(Semaphore::new(1)), |_, _, legal| legal[0])
        .await;
    assert!(matches!(step, LoopStep::Stop), "replaced loop must stop");
    assert_eq!(snapshot(&game), before);
    assert_eq!(
        serde_json::to_value(replacement.lock().unwrap().table_snapshot()).unwrap(),
        replacement_before
    );
    assert!(Arc::ptr_eq(
        &game.states.lock().unwrap()[&game.key],
        &replacement
    ));
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn removed_registry_cancels_work_waiting_for_a_calculation_slot() {
    let (game, mut messages) = super::automatic::table();
    let before = snapshot(&game);
    let slots = Arc::new(Semaphore::new(1));
    let held = slots.clone().acquire_owned().await.unwrap();
    let waiting = game.advance(None, slots.clone(), |_, _, _| {
        panic!("removed registry must cancel before calculation starts")
    });
    tokio::pin!(waiting);
    assert!(poll!(&mut waiting).is_pending());
    game.states.lock().unwrap().remove(&game.key);
    timeout(Duration::from_secs(1), &mut waiting).await.unwrap();
    assert_eq!(snapshot(&game), before);
    assert!(messages.try_recv().is_err());
    assert_eq!(slots.available_permits(), 0);
    drop(held);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_registry_cancels_running_work_before_the_worker_finishes() {
    let (game, mut messages) = super::automatic::table();
    let before = snapshot(&game);
    let slots = Arc::new(Semaphore::new(1));
    let (release, task, _) = super::automatic::blocked_choice(game.clone(), slots.clone()).await;
    game.states.lock().unwrap().remove(&game.key);
    timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        slots.available_permits(),
        0,
        "worker retains the permit until it finishes"
    );
    assert_eq!(snapshot(&game), before);
    assert!(messages.try_recv().is_err());
    release.send(()).unwrap();
    let _permit = timeout(DEADLINE, slots.acquire()).await.unwrap().unwrap();
    assert_eq!(snapshot(&game), before);
    assert!(messages.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_registry_rejects_a_computed_action_waiting_for_the_service() {
    let (game, mut messages) = super::automatic::table();
    let before = snapshot(&game);
    let replacement = Arc::new(Mutex::new(game.state.lock().unwrap().clone()));
    let replacement_before =
        serde_json::to_value(replacement.lock().unwrap().table_snapshot()).unwrap();
    let slots = Arc::new(Semaphore::new(1));
    let (release, task, _) = super::automatic::blocked_choice(game.clone(), slots.clone()).await;
    let holding = game.service.lock().await;
    release.send(()).unwrap();
    let _permit = timeout(DEADLINE, slots.acquire()).await.unwrap().unwrap();
    assert!(
        !task.is_finished(),
        "computed action must wait for the service lock"
    );
    game.states
        .lock()
        .unwrap()
        .insert(game.key.clone(), replacement.clone());
    drop(holding);
    timeout(DEADLINE, task).await.unwrap().unwrap();
    assert_eq!(snapshot(&game), before);
    assert_eq!(
        serde_json::to_value(replacement.lock().unwrap().table_snapshot()).unwrap(),
        replacement_before
    );
    assert!(Arc::ptr_eq(
        &game.states.lock().unwrap()[&game.key],
        &replacement
    ));
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn replaced_registry_is_preserved_during_old_loop_cleanup() {
    let (game, mut messages) = super::automatic::table();
    let before = snapshot(&game);
    let replacement = Arc::new(Mutex::new(game.state.lock().unwrap().clone()));
    game.states
        .lock()
        .unwrap()
        .insert(game.key.clone(), replacement.clone());
    game.cleanup().await;
    assert_eq!(snapshot(&game), before);
    assert!(Arc::ptr_eq(
        &game.states.lock().unwrap()[&game.key],
        &replacement
    ));
    assert!(Arc::ptr_eq(
        &game
            .service
            .lock()
            .await
            .room_common_state(&game.key)
            .unwrap(),
        &game.common
    ));
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn current_game_over_remains_registered_for_terminal_rejoin() {
    let (game, mut messages) = super::automatic::table();
    game.state.lock().unwrap().phase = DominoesPhase::GameOver;
    let before = snapshot(&game);
    game.cleanup().await;
    assert_eq!(snapshot(&game), before);
    assert!(Arc::ptr_eq(
        &game.states.lock().unwrap()[&game.key],
        &game.state
    ));
    assert!(Arc::ptr_eq(
        &game
            .service
            .lock()
            .await
            .room_common_state(&game.key)
            .unwrap(),
        &game.common
    ));
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn replaced_room_removes_the_old_game_over_registry() {
    let (game, mut messages) = super::automatic::table();
    game.state.lock().unwrap().phase = DominoesPhase::GameOver;
    let before = snapshot(&game);
    let replacement = game
        .service
        .lock()
        .await
        .reset_room_common_state_for_new_game(&game.key)
        .unwrap();
    game.cleanup().await;
    assert_eq!(snapshot(&game), before);
    assert!(!game.states.lock().unwrap().contains_key(&game.key));
    assert!(Arc::ptr_eq(
        &game
            .service
            .lock()
            .await
            .room_common_state(&game.key)
            .unwrap(),
        &replacement
    ));
    assert!(messages.try_recv().is_err());
}

#[path = "registry/failure.rs"]
mod failure;
