use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

fn poison<T>(mutex: &Mutex<T>) {
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("injected state failure before registry pruning");
        }))
        .is_err()
    );
}

async fn pruned_failure_retires_current_room(count: u64, poison_common: bool) {
    let fixture = Fixture::with_player_count(count);
    let active = fixture.active.clone();
    let healthy = fixture.handler.state("other").unwrap();
    let healthy_before = healthy.lock().unwrap().core.state_for(0);
    let (sender, mut received, _disconnected) = ws_common::session_sender_channel(8);
    active.senders.lock().await.insert(2, sender);
    let (completed, loop_exit) = oneshot::channel();
    {
        let service = active.service.lock().await;
        let guard = service.game_loop_guard(&active.key).unwrap();
        let loop_active = active.clone();
        assert!(
            guard.spawn(active.service.clone(), active.senders.clone(), async move {
                loop_active
                    .run(Arc::new(Semaphore::new(1)), AutomaticTurn::calculate)
                    .await;
                completed.send(()).ok();
            },)
        );
        if poison_common {
            poison(&active.common);
        } else {
            poison(&active.round);
        }
        // 保持服务锁，确定其他请求先清索引、原后台随后检查，避免依赖调度运气。
        fixture.handler.prune(&service);
        assert!(fixture.handler.state("primary").is_none());
        assert!(service.room_exists("primary"));
    }
    let exited = tokio::time::timeout(Duration::from_secs(3), loop_exit)
        .await
        .expect("pruned damaged loop must finish");
    let service = active.service.lock().await;
    assert!(
        !service.room_exists("primary"),
        "pruning must not leave a running room without its loop"
    );
    assert!(exited.is_err(), "damaged loop must reach supervision");
    for session in 1..1 + count {
        assert!(service.room_key_of(session).is_none());
    }
    assert!(service.room_exists("other"));
    for session in 11..11 + count {
        assert_eq!(service.room_key_of(session).as_deref(), Some("other"));
    }
    assert_eq!(healthy.lock().unwrap().core.state_for(0), healthy_before);
    assert_eq!(active.common.is_poisoned(), poison_common);
    assert!(active.round.is_poisoned());
    assert!(!active.states.is_poisoned());
    assert!(!active.states.lock().unwrap().contains_key("primary"));
    assert!(Arc::ptr_eq(
        &active.states.lock().unwrap()["other"],
        &healthy
    ));
    let frame = received.try_recv().expect("damaged room must be notified");
    let tokio_tungstenite::tungstenite::Message::Text(frame) = frame else {
        panic!("expected text event");
    };
    let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(value["code"], WsCode::DISBAND as i32);
    assert!(received.try_recv().is_err(), "notify exactly once");
}

#[tokio::test]
async fn pruned_poisoned_round_retires_four_player_room() {
    pruned_failure_retires_current_room(4, false).await;
}

#[tokio::test]
async fn pruned_poisoned_round_retires_six_player_room() {
    pruned_failure_retires_current_room(6, false).await;
}

#[tokio::test]
async fn pruned_poisoned_common_retires_four_player_room() {
    pruned_failure_retires_current_room(4, true).await;
}

#[tokio::test]
async fn pruned_poisoned_common_retires_six_player_room() {
    pruned_failure_retires_current_room(6, true).await;
}

#[tokio::test]
async fn removed_healthy_registry_entry_exits_without_actions_or_retiring_room() {
    for count in [4, 6] {
        let fixture = Fixture::with_player_count(count);
        let active = fixture.active.clone();
        let before = active.round.lock().unwrap().core.state_for(0);
        fixture
            .handler
            .remove_state_if_same("primary", &active.round);
        tokio::time::timeout(
            Duration::from_secs(2),
            active
                .clone()
                .run(Arc::new(Semaphore::new(1)), |_| panic!("removed turn")),
        )
        .await
        .expect("removed healthy loop must exit");
        assert!(active.service.lock().await.room_exists("primary"));
        assert_eq!(active.round.lock().unwrap().core.state_for(0), before);
        assert!(!active.round.is_poisoned());
        assert!(!active.common.is_poisoned());
    }
}

#[tokio::test]
async fn stale_poisoned_loop_preserves_replacement_registry_and_room() {
    for count in [4, 6] {
        for poison_common in [false, true] {
            let mut fixture = Fixture::with_player_count(count);
            let active = fixture.active.clone();
            let replacement = {
                let mut service = active.service.lock().await;
                // 正常清桌后重新开局，旧循环仍持有旧状态。
                service.clear_room_game_state("primary");
                fixture
                    .handler
                    .remove_state_if_same("primary", &active.round);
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
            assert!(!Arc::ptr_eq(&replacement, &active.round));
            if poison_common {
                poison(&active.common);
            } else {
                poison(&active.round);
            }
            tokio::time::timeout(
                Duration::from_secs(2),
                active
                    .clone()
                    .run(Arc::new(Semaphore::new(1)), |_| panic!("stale turn")),
            )
            .await
            .expect("stale loop must exit without reading poisoned old state");
            assert!(active.service.lock().await.room_exists("primary"));
            assert!(Arc::ptr_eq(
                &fixture.handler.state("primary").unwrap(),
                &replacement
            ));
            assert_eq!(replacement.lock().unwrap().core.state_for(0), before);
            assert!(!replacement.is_poisoned());
            assert_eq!(active.common.is_poisoned(), poison_common);
            assert_eq!(active.round.is_poisoned(), !poison_common);
        }
    }
}
