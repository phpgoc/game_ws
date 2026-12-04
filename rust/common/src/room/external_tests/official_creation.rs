use super::*;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

fn room(key: &str) -> RoomService {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", key, "fixture-session");
    service
}

#[tokio::test]
async fn authorized_roster_preserves_disconnected_humans_and_excludes_ai_for_every_official_game() {
    for (game, seats) in [
        (GameId::LANDLORD, 3),
        (GameId::SHENYANG_MAHJONG, 4),
        (GameId::TRACTOR, 4),
        (GameId::UPGRADE, 4),
        (GameId::DOMINOES, 4),
        (GameId::WHO_IS_LANDLORD, 3),
        (GameId::NIANGNIANG, 4),
        (GameId::NIANGNIANG, 6),
    ] {
        let mut service = RoomService::with_ai_players_enabled(true);
        let key = format!("bound-roster-{}-{seats}", game as i32);
        let humans = seats - 1;
        let mut expected_ids = HashMap::new();
        for position in 0..humans {
            let user_id = 100 - position as i32;
            let session = position as u64 + 1;
            let joined = service
                .handle_common_request_with_game_identity(
                    session,
                    &WsRequest {
                        route: Routes::JOIN as i32,
                        data: json!({
                            "name": format!("player-{position}"),
                            "password": key,
                            "game_id": game as i32,
                            "session_id": format!("expired-after-join-{position}"),
                        }),
                    },
                    |id| id == game,
                    Some(user_id),
                    || (GameSettings::new(1, seats), HashMap::new()),
                )
                .unwrap();
            assert!(has_response(&joined, Routes::JOIN, WsResponseCode::JOINED));
            expected_ids.insert(position, user_id);
        }
        let added = service
            .handle_common_request(
                1,
                &WsRequest {
                    route: Routes::ADD_AI as i32,
                    data: json!({"count": 1}),
                },
                game,
                || (GameSettings::new(1, seats), HashMap::new()),
            )
            .unwrap();
        assert!(has_response(&added, Routes::ADD_AI, WsResponseCode::OK));
        service.disconnect(humans as u64);
        assert_eq!(service.room_members(&key).len(), seats);
        let common = service.room_common_state(&key).unwrap();
        assert!(common.lock().unwrap().is_disconnected(humans - 1));
        let expected_users = (0..humans)
            .map(|position| expected_ids[&position])
            .collect::<Vec<_>>();
        let (finished, finalizer) = tokio::sync::oneshot::channel();
        service.spawn_room_official_match_for_players(
            &key,
            move |owner, users, _| async move {
                assert_eq!(owner, 100);
                assert_eq!(users, expected_users);
                Ok::<_, anyhow::Error>(Some(101))
            },
            move |id| async move {
                finished.send(id).unwrap();
            },
        );
        let handle = service.room_official_match(&key).unwrap();
        let (tasks, failures) = service.close_runtime_tasks();
        assert!(failures.is_empty());
        assert_eq!(crate::official::drain_official_tasks(tasks).await, 0);
        let info = handle.wait().await.unwrap();
        assert_eq!(info.user_ids_by_position, expected_ids, "{game:?}/{seats}");
        assert_eq!(info.id, finalizer.await.unwrap());
    }
}

#[tokio::test]
async fn creation_future_constructor_runs_on_the_worker_instead_of_inline() {
    let service = Arc::new(tokio::sync::Mutex::new(room("deferred")));
    let calls = Arc::new(AtomicUsize::new(0));
    let handle = {
        let mut service_guard = service.lock().await;
        service_guard.spawn_room_official_match(
            "deferred",
            {
                let service = service.clone();
                let calls = calls.clone();
                move |sessions, key| {
                    assert!(
                        service.try_lock().is_ok(),
                        "constructor must not run inline on the request stack"
                    );
                    assert_eq!(key, "deferred");
                    assert_eq!(sessions[0].session_id, "fixture-session");
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Some((101, HashMap::new())))
                }
            },
            |_| async {},
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "constructor runs only after the task is scheduled"
        );
        service_guard.room_official_match("deferred").unwrap()
    };
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), handle.wait())
            .await
            .unwrap()
            .unwrap()
            .id,
        101
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (tasks, failures) = service.lock().await.close_runtime_tasks();
    assert!(failures.is_empty());
    crate::official::drain_official_tasks(tasks).await;
}

#[tokio::test]
async fn creation_constructor_panic_is_isolated_and_wakes_waiters_without_breaking_other_matches() {
    let mut service = room("panic");
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        service.spawn_room_official_match::<_, _, _, ()>(
            "panic",
            |_, _| -> std::future::Ready<Option<(i32, HashMap<usize, i32>)>> {
                panic!("injected match creation constructor panic");
            },
            |_| async {
                panic!("failed creation must not finalize a nonexistent match");
            },
        );
    }));
    assert!(
        accepted.is_ok(),
        "constructor panic must not unwind the request handler"
    );
    let handle = service.room_official_match("panic").unwrap();
    let (settled, settlement) = tokio::sync::oneshot::channel();
    assert!(handle.spawn_settlement(move |handle| async move {
        assert!(handle.wait().await.is_none());
        settled.send(()).unwrap();
    }));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), handle.wait())
            .await
            .unwrap()
            .is_none()
    );
    join_member(&mut service, 2, "other", "healthy", "other-session");
    let (finished, result) = tokio::sync::oneshot::channel();
    service.spawn_room_official_match(
        "healthy",
        |_, _| async { Some((202, HashMap::new())) },
        move |id| async move {
            finished.send(id).unwrap();
        },
    );
    let handle = service.room_official_match("healthy").unwrap();
    assert_eq!(handle.wait().await.unwrap().id, 202);
    let (tasks, failures) = service.close_runtime_tasks();
    assert!(failures.is_empty());
    crate::official::drain_official_tasks(tasks).await;
    settlement
        .await
        .expect("creation panic must release waiting settlements");
    assert_eq!(result.await.unwrap(), 202);
}

#[tokio::test]
async fn repeated_creation_is_rejected_before_either_constructor_is_polled() {
    let mut service = room("once");
    let calls = Arc::new(AtomicUsize::new(0));
    service.spawn_room_official_match(
        "once",
        {
            let calls = calls.clone();
            move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Some((101, HashMap::new())))
            }
        },
        |_| async {},
    );
    service.spawn_room_official_match::<_, _, _, ()>(
        "once",
        |_, _| -> std::future::Ready<Option<(i32, HashMap<usize, i32>)>> {
            panic!("duplicate constructor must not run");
        },
        |_| async {
            panic!("duplicate finalizer must not run");
        },
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let handle = service.room_official_match("once").unwrap();
    assert_eq!(handle.wait().await.unwrap().id, 101);
    let (tasks, _) = service.close_runtime_tasks();
    crate::official::drain_official_tasks(tasks).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn accepted_creation_and_finalizer_survive_stop_before_constructor_is_polled() {
    let mut service = room("accepted");
    let calls = Arc::new(AtomicUsize::new(0));
    let (finished, finalizer) = tokio::sync::oneshot::channel();
    service.spawn_room_official_match(
        "accepted",
        {
            let calls = calls.clone();
            move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Some((101, HashMap::new())))
            }
        },
        move |id| async move {
            finished.send(id).unwrap();
        },
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let handle = service.room_official_match("accepted").unwrap();
    let (tasks, failures) = service.close_runtime_tasks();
    assert!(failures.is_empty());
    tokio::time::timeout(
        Duration::from_secs(2),
        crate::official::drain_official_tasks(tasks),
    )
    .await
    .unwrap();
    assert_eq!(handle.wait().await.unwrap().id, 101);
    assert_eq!(finalizer.await.unwrap(), 101);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn closed_task_scope_neither_calls_creation_constructor_nor_installs_a_match_handle() {
    let mut service = room("closed");
    let (tasks, failures) = service.close_runtime_tasks();
    assert!(failures.is_empty());
    crate::official::drain_official_tasks(tasks).await;
    let calls = Arc::new(AtomicUsize::new(0));
    service.spawn_room_official_match(
        "closed",
        {
            let calls = calls.clone();
            move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Some((101, HashMap::new())))
            }
        },
        |_| async {},
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "rejected creation must not execute constructor side effects"
    );
    assert!(
        service.room_official_match("closed").is_none(),
        "rejected creation must not install an unstarted match handle"
    );
}

#[tokio::test]
async fn closed_task_scope_does_not_install_a_handle_even_for_a_pure_constructor() {
    let mut service = room("closed");
    let (tasks, _) = service.close_runtime_tasks();
    crate::official::drain_official_tasks(tasks).await;
    service.spawn_room_official_match(
        "closed",
        |_, _| async { Some((101, HashMap::new())) },
        |_| async {},
    );
    assert!(
        service.room_official_match("closed").is_none(),
        "rejected creation must not appear accepted"
    );
}

#[tokio::test]
async fn fallible_creation_distinguishes_skips_and_errors_and_does_not_retry_in_place() {
    for fails in [false, true] {
        let mut service = room("creation-result");
        let calls = Arc::new(AtomicUsize::new(0));
        service.spawn_room_official_match(
            "creation-result",
            {
                let calls = calls.clone();
                move |_, _| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if fails {
                        Err(anyhow::anyhow!("injected creation error"))
                    } else {
                        Ok(None)
                    }
                }
            },
            |_| std::future::ready(()),
        );
        let handle = service.room_official_match("creation-result").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), handle.wait())
                .await
                .unwrap()
                .is_none()
        );
        service.spawn_room_official_match(
            "creation-result",
            |_, _| -> std::future::Ready<Option<(i32, HashMap<usize, i32>)>> {
                panic!("a resolved creation must not be retried for the same match");
            },
            |_| std::future::ready(()),
        );
        let (tasks, failures) = service.close_runtime_tasks();
        assert!(failures.is_empty());
        assert_eq!(
            crate::official::drain_official_tasks(tasks).await,
            usize::from(fails)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn authorized_player_creation_propagates_errors_and_preserves_skipped_and_successful_results()
{
    for outcome in [0, 1, 2] {
        let mut service = RoomService::default();
        service
            .handle_common_request_with_game_identity(
                1,
                &crate::ClientRequest {
                    route: Routes::JOIN as i32,
                    data: json!({
                        "name": "owner", "password": "bound-creation",
                        "game_id": GameId::LANDLORD as i32, "session_id": "fixture",
                    }),
                },
                |game| game == GameId::LANDLORD,
                Some(42),
                settings,
            )
            .unwrap();
        let (finished, finalizer) = tokio::sync::oneshot::channel();
        service.spawn_room_official_match_for_players(
            "bound-creation",
            move |owner, users, _| async move {
                assert_eq!(owner, 42);
                assert_eq!(users, [42]);
                match outcome {
                    0 => Ok(None),
                    1 => Err(anyhow::anyhow!("injected authorized creation failure")),
                    _ => Ok(Some(101)),
                }
            },
            move |id| async move {
                finished.send(id).unwrap();
            },
        );
        let handle = service.room_official_match("bound-creation").unwrap();
        let (tasks, failures) = service.close_runtime_tasks();
        assert!(failures.is_empty());
        assert_eq!(
            crate::official::drain_official_tasks(tasks).await,
            usize::from(outcome == 1)
        );
        let info = handle.wait().await;
        if outcome == 2 {
            let info = info.unwrap();
            assert_eq!(info.id, finalizer.await.unwrap());
            assert_eq!(info.user_id(0), Some(42));
        } else {
            assert!(info.is_none());
            assert!(finalizer.await.is_err());
        }
    }
}
