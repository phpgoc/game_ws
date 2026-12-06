use super::*;
use crate::{ClientRequest, GameSettings, session_sender_channel};
use share_type_public::{GameId, Routes, WsCode};
use std::{collections::HashMap, time::Duration};

mod delivery;

fn room() -> RoomService {
    let mut room = RoomService::default();
    for (session, key) in [(1, "broken"), (2, "broken"), (3, "healthy")] {
        room.handle_common_request(
            session,
            &ClientRequest {
                route: Routes::JOIN as i32,
                data: serde_json::json!({"name":format!("p{session}"), "password":key,
                "game_id":GameId::LANDLORD as i32}),
            },
            GameId::LANDLORD,
            || (GameSettings::new(1, 3), HashMap::new()),
        )
        .unwrap();
    }
    room
}

#[tokio::test]
async fn stale_guards_never_poll_a_loop_after_its_game_has_been_replaced() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for replacement in 0..5 {
        let service = Arc::new(Mutex::new(room()));
        let calls = Arc::new(AtomicUsize::new(0));
        let senders = Arc::new(Mutex::new(HashMap::new()));
        let (tasks, failures) = {
            let mut room = service.lock().await;
            let guard = room.game_loop_guard("broken").unwrap();
            match replacement {
                0 => {
                    room.reset_room_common_state_for_new_game("broken").unwrap();
                }
                1 => room.clear_room_game_state("broken"),
                2 => room.set_room_game_state("broken", Box::new(crate::SharedGameState::new())),
                3 => {
                    let old = room.room_common_state("broken").unwrap();
                    assert!(room.clear_room_game_state_if_same("broken", &old));
                }
                _ => {
                    room.retire_room("broken", true, None).unwrap();
                    room.handle_common_request(
                        2,
                        &ClientRequest {
                            route: Routes::JOIN as i32,
                            data: serde_json::json!({"name":"replacement", "password":"broken",
                            "game_id":GameId::LANDLORD as i32}),
                        },
                        GameId::LANDLORD,
                        || (GameSettings::new(1, 3), HashMap::new()),
                    )
                    .unwrap();
                }
            }
            let stale_calls = calls.clone();
            let capture = Arc::new(());
            let dropped = Arc::downgrade(&capture);
            assert!(!guard.spawn(service.clone(), senders.clone(), async move {
                let _capture = capture;
                stale_calls.fetch_add(1, Ordering::SeqCst);
            }));
            assert!(
                dropped.upgrade().is_none(),
                "rejected loop must release captures"
            );
            let replacement_calls = calls.clone();
            assert!(room.game_loop_guard("broken").unwrap().spawn(
                service.clone(),
                senders.clone(),
                async move {
                    replacement_calls.fetch_add(100, Ordering::SeqCst);
                }
            ));
            let fresh_calls = calls.clone();
            assert!(room.game_loop_guard("healthy").unwrap().spawn(
                service.clone(),
                senders,
                async move {
                    fresh_calls.fetch_add(10, Ordering::SeqCst);
                }
            ));
            room.close_runtime_tasks()
        };
        assert!(failures.is_empty());
        assert_eq!(crate::official::drain_official_tasks(tasks).await, 0);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            110,
            "replacement {replacement}"
        );
        assert!(service.lock().await.room_exists("broken"));
    }
}

#[tokio::test]
async fn accepted_but_unpolled_loops_skip_replaced_games_without_reporting_a_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for replacement in 0..5 {
        let service = Arc::new(Mutex::new(room()));
        let senders = Arc::new(Mutex::new(HashMap::new()));
        let (sender, mut messages, _disconnected) = session_sender_channel(8);
        senders.lock().await.insert(2, sender);
        let calls = Arc::new(AtomicUsize::new(0));
        let capture = Arc::new(());
        let captured = Arc::downgrade(&capture);
        let current = {
            let mut room = service.lock().await;
            let old_calls = calls.clone();
            assert!(room.game_loop_guard("broken").unwrap().spawn(
                service.clone(),
                senders.clone(),
                async move {
                    let _capture = capture;
                    old_calls.fetch_add(1, Ordering::SeqCst);
                    panic!("unpolled old loop must not inspect its obsolete state");
                },
            ));
            // current-thread 执行器尚未让出，旧任务已接受但尚未首次轮询。
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            match replacement {
                0 => {
                    room.reset_room_common_state_for_new_game("broken").unwrap();
                }
                1 => room.clear_room_game_state("broken"),
                2 => room.set_room_game_state("broken", Box::new(crate::SharedGameState::new())),
                3 => {
                    let old = room.room_common_state("broken").unwrap();
                    assert!(room.clear_room_game_state_if_same("broken", &old));
                }
                _ => {
                    room.retire_room("broken", true, None).unwrap();
                    room.handle_common_request(
                        2,
                        &ClientRequest {
                            route: Routes::JOIN as i32,
                            data: serde_json::json!({"name":"new-player","password":"broken",
                                "game_id":GameId::LANDLORD as i32}),
                        },
                        GameId::LANDLORD,
                        || (GameSettings::new(1, 3), HashMap::new()),
                    )
                    .unwrap();
                }
            }
            room.room_common_state("broken").unwrap()
        };
        let fresh_calls = calls.clone();
        let (completed, completion) = tokio::sync::oneshot::channel();
        {
            let room = service.lock().await;
            assert!(room.game_loop_guard("broken").unwrap().spawn(
                service.clone(),
                senders.clone(),
                async move {
                    fresh_calls.fetch_add(100, Ordering::SeqCst);
                    completed.send(()).unwrap();
                },
            ));
        }
        tokio::time::timeout(Duration::from_secs(2), completion)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while captured.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("obsolete task releases its captures without polling the loop");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            100,
            "replacement {replacement}"
        );
        assert!(captured.upgrade().is_none(), "obsolete captures released");
        assert!(messages.try_recv().is_err(), "no old-loop DISBAND");
        {
            let room = service.lock().await;
            assert!(room.room_exists("broken"));
            assert!(room.room_exists("healthy"));
            assert!(Arc::ptr_eq(
                &room.room_common_state("broken").unwrap(),
                &current
            ));
            assert!(!current.lock().unwrap().stop_requested);
        }
        let (tasks, failures) = service.lock().await.close_runtime_tasks();
        assert!(failures.is_empty());
        assert_eq!(crate::official::drain_official_tasks(tasks).await, 0);
    }
}

#[tokio::test]
async fn accepted_but_unpolled_loop_is_dropped_after_room_removal_during_shutdown() {
    let service = Arc::new(Mutex::new(room()));
    let capture = Arc::new(());
    let captured = Arc::downgrade(&capture);
    let (tasks, failures) = {
        let mut room = service.lock().await;
        assert!(room.game_loop_guard("broken").unwrap().spawn(
            service.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            async move {
                let _capture = capture;
                panic!("removed room loop must never be polled");
            },
        ));
        room.retire_room("broken", true, None).unwrap();
        room.close_runtime_tasks()
    };
    assert!(failures.is_empty());
    assert_eq!(crate::official::drain_official_tasks(tasks).await, 0);
    assert!(captured.upgrade().is_none());
    let room = service.lock().await;
    assert!(!room.room_exists("broken"));
    assert_eq!(room.room_key_of(1), None);
    assert_eq!(room.room_key_of(2), None);
    assert!(room.room_exists("healthy"));
    assert_eq!(room.room_key_of(3).as_deref(), Some("healthy"));
}

#[tokio::test]
async fn poisoned_game_loop_retires_only_its_room_and_preserves_other_accepted_tasks() {
    let service = Arc::new(Mutex::new(room()));
    let common = service.lock().await.room_common_state("broken").unwrap();
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let (sender, mut received, _disconnected) = session_sender_channel(8);
    senders.lock().await.insert(2, sender);
    let (finished, finalizer) = tokio::sync::oneshot::channel();
    let (accepted, healthy) = tokio::sync::oneshot::channel();
    {
        let mut room = service.lock().await;
        // 使用独立于游戏循环的官方任务证明清理不会取消已接受的写入。
        room.set_room_official_match("healthy", 202, HashMap::new());
        assert!(
            room.room_official_match("healthy")
                .unwrap()
                .spawn_settlement(|_| async move {
                    accepted.send(()).unwrap();
                })
        );
        // 建档入口需要会话标记，测试直接检查受损房间结束信号。
        room.rooms.get_mut("broken").unwrap().official_match = crate::OfficialMatchHandle::spawn(
            &tokio::runtime::Handle::current(),
            room.official_tasks.clone(),
            async { Ok(Some((101, HashMap::new()))) },
            move |id| async move {
                finished.send(id).unwrap();
            },
        );
        assert!(room.game_loop_guard("broken").unwrap().spawn(
            service.clone(),
            senders.clone(),
            async move {
                let _common = common.lock().unwrap();
                panic!("injected game loop panic");
            },
        ));
    }
    let frame = tokio::time::timeout(Duration::from_secs(2), received.recv())
        .await
        .unwrap()
        .unwrap();
    let tokio_tungstenite::tungstenite::Message::Text(frame) = frame else {
        panic!("text event")
    };
    let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(value["code"], WsCode::DISBAND as i32);
    let (tasks, failures) = {
        let mut room = service.lock().await;
        assert!(!room.room_exists("broken"));
        assert_eq!(room.room_key_of(1), None);
        assert_eq!(room.room_key_of(2), None);
        assert_eq!(room.room_key_of(3).as_deref(), Some("healthy"));
        room.close_runtime_tasks()
    };
    assert!(failures.is_empty());
    assert_eq!(crate::official::drain_official_tasks(tasks).await, 1);
    assert_eq!(finalizer.await.unwrap(), 101);
    healthy.await.unwrap();
}

#[tokio::test]
async fn old_game_loop_panic_cannot_retire_replaced_cleared_or_recreated_game() {
    for replacement in 0..5 {
        let service = Arc::new(Mutex::new(room()));
        let (release, pending) = tokio::sync::oneshot::channel();
        let (started, starting) = tokio::sync::oneshot::channel();
        {
            let room = service.lock().await;
            let guard = room.game_loop_guard("broken").unwrap();
            assert!(guard.spawn(
                service.clone(),
                Arc::new(Mutex::new(HashMap::new())),
                async move {
                    started.send(()).unwrap();
                    pending.await.unwrap();
                    panic!("late old loop failure");
                }
            ));
        }
        // 明确区分已经执行的旧循环与仅登记、尚未首次轮询的旧任务。
        tokio::time::timeout(Duration::from_secs(2), starting)
            .await
            .unwrap()
            .unwrap();
        let (tasks, failures) = {
            let mut room = service.lock().await;
            match replacement {
                0 => {
                    room.reset_room_common_state_for_new_game("broken").unwrap();
                }
                1 => {
                    room.clear_room_game_state("broken");
                }
                2 => {
                    room.set_room_game_state("broken", Box::new(crate::SharedGameState::new()));
                }
                3 => {
                    let old = room.room_common_state("broken").unwrap();
                    assert!(room.clear_room_game_state_if_same("broken", &old));
                }
                _ => {
                    room.retire_room("broken", true, None).unwrap();
                    room.handle_common_request(
                        2,
                        &ClientRequest {
                            route: Routes::JOIN as i32,
                            data: serde_json::json!({"name":"new-player", "password":"broken",
                            "game_id":GameId::LANDLORD as i32}),
                        },
                        GameId::LANDLORD,
                        || (GameSettings::new(1, 3), HashMap::new()),
                    )
                    .unwrap();
                }
            }
            room.close_runtime_tasks()
        };
        assert!(failures.is_empty());
        release.send(()).unwrap();
        assert_eq!(crate::official::drain_official_tasks(tasks).await, 1);
        let room = service.lock().await;
        assert!(room.room_exists("broken"), "replacement {replacement}");
        assert_eq!(room.room_key_of(2).as_deref(), Some("broken"));
    }
}

#[tokio::test]
async fn successful_loop_does_not_retire_room_and_closed_scope_never_polls_loop() {
    let service = Arc::new(Mutex::new(room()));
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let (completed, completion) = tokio::sync::oneshot::channel();
    let (tasks, failures) = {
        let mut room = service.lock().await;
        assert!(room.game_loop_guard("broken").unwrap().spawn(
            service.clone(),
            senders.clone(),
            async move { completed.send(()).unwrap() }
        ));
        room.close_runtime_tasks()
    };
    assert!(failures.is_empty());
    assert_eq!(crate::official::drain_official_tasks(tasks).await, 0);
    completion
        .await
        .expect("shutdown still polls accepted current-instance work");
    let room = service.lock().await;
    assert!(room.room_exists("broken"));
    assert!(
        !room
            .game_loop_guard("broken")
            .unwrap()
            .spawn(service.clone(), senders, async {
                panic!("rejected loop must never be polled");
            })
    );
}

#[tokio::test]
async fn draining_waits_for_accepted_loop_and_releases_service_ownership() {
    let service = Arc::new(Mutex::new(room()));
    let weak = Arc::downgrade(&service);
    let (release, pending) = tokio::sync::oneshot::channel();
    let (tasks, failures) = {
        let mut room = service.lock().await;
        assert!(room.game_loop_guard("broken").unwrap().spawn(
            service.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            async move {
                pending.await.unwrap();
            },
        ));
        room.close_runtime_tasks()
    };
    assert!(failures.is_empty());
    drop(service);
    let drain = crate::official::drain_official_tasks(tasks);
    tokio::pin!(drain);
    assert!(futures_util::poll!(&mut drain).is_pending());
    assert!(weak.upgrade().is_some());
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), drain)
            .await
            .unwrap(),
        0
    );
    assert!(weak.upgrade().is_none());
}
