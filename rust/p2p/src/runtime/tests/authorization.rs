use super::*;

#[path = "admission.rs"]
mod admission;
#[path = "join_cancellation.rs"]
mod join_cancellation;

#[path = "network_state.rs"]
mod network_state;

fn pending_permission() -> (P2pRuntimeOptions, Arc<Notify>, Arc<AtomicBool>) {
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let started = Arc::clone(&started);
        let dropped = Arc::clone(&dropped);
        move |session| {
            let started = Arc::clone(&started);
            let dropped = Arc::clone(&dropped);
            Box::pin(async move {
                if session.as_deref() == Some("pending-check") {
                    let _guard = PermissionGuard(dropped);
                    started.notify_one();
                    std::future::pending().await
                } else {
                    true
                }
            })
        }
    }));
    (options, started, dropped)
}

async fn pending_join(client: &mut Client) {
    client
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::JOIN as i32,
                "data": {
                    "game": "quoridor", "room": "shutdown-room",
                    "name": "pending", "session_id": "pending-check",
                },
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
}

async fn finish(
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<anyhow::Result<P2pRuntimeStats>>,
) {
    stop.send(true).unwrap();
    let stats = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
}

async fn receive(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if predicate(&value) {
                    return value;
                }
            }
        }
    })
    .await
    .expect("response arrives before deadline")
}

#[tokio::test]
async fn close_during_permission_check_cancels_it_without_stopping_listener() {
    disconnect_during_permission_check(false).await;
}

#[tokio::test]
async fn eof_during_permission_check_cancels_it_without_stopping_listener() {
    disconnect_during_permission_check(true).await;
}

#[tokio::test]
async fn control_frame_flood_cancels_pending_permission_and_releases_capacity() {
    let (options, started, dropped) = pending_permission();
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut client, _) = connect_async(&url).await.unwrap();
    pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    for _ in 0..256 {
        if client.send(Message::Pong(Vec::new().into())).await.is_err() {
            break;
        }
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    if disconnected.is_ok() {
        assert_eq!(stats.room_count().await, 0);
        let (mut healthy, _) = connect_async(&url).await.unwrap();
        join(&mut healthy, "healthy").await;
        joined(&mut healthy).await;
    }
    finish(stop, task).await;
    disconnected.expect("rate limiting must cancel permission work before its deadline");
    assert!(was_cancelled);
}

async fn disconnect_during_permission_check(abrupt: bool) {
    let (options, started, dropped) = pending_permission();
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut client, _) = connect_async(&url).await.unwrap();
    pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    if abrupt {
        drop(client);
    } else {
        client.close(None).await.unwrap();
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    if disconnected.is_ok() {
        assert_eq!(stats.room_count().await, 0);
        let (mut healthy, _) = connect_async(&url).await.unwrap();
        join(&mut healthy, "healthy").await;
        joined(&mut healthy).await;
    }
    finish(stop, task).await;
    disconnected.expect("disconnect cancels pending permission without waiting for idle timeout");
    assert!(
        was_cancelled,
        "permission future was dropped before stopping server"
    );
}

#[tokio::test]
async fn permission_timeout_keeps_stun_available_without_granting_turn() {
    let (options, started, dropped) = pending_permission();
    let (stop, stats, address, task) = start(options).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let response: Value = serde_json::from_str(&text).unwrap();
                if response["route"] == P2pRoutes::JOIN as i32 {
                    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                    break;
                }
            }
        }
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    if result.is_ok() {
        let ice = receive(&mut client, |value| {
            value["code"] == P2pWsCode::ICE_CONFIG as i32
        })
        .await;
        assert_eq!(ice["data"]["turn_enabled"], false);
        assert_eq!(ice["data"]["ice_servers"].as_array().unwrap().len(), 1);
        assert_eq!(stats.client_count(), 1);
        let (mut peer, _) = connect_async(format!("ws://{address}")).await.unwrap();
        join(&mut peer, "allowed-peer").await;
        joined(&mut peer).await;
        for socket in [&mut client, &mut peer] {
            socket
                .send(Message::Text(
                    serde_json::json!({
                        "route": P2pRoutes::NETWORK_RESULT as i32, "data": {"direct": false},
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            receive(socket, |value| {
                value["route"] == P2pRoutes::NETWORK_RESULT as i32
            })
            .await;
        }
        for socket in [&mut client, &mut peer] {
            receive(socket, |value| {
                value["code"] == P2pWsCode::START_STATE as i32
                    && value["data"]["state"] == P2pStartState::BLOCKED as i32
            })
            .await;
            socket
                .send(Message::Text(
                    serde_json::json!({
                        "route": P2pRoutes::REFRESH_ICE_CONFIG as i32, "data": {},
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let ice = receive(socket, |value| {
                value["code"] == P2pWsCode::ICE_CONFIG as i32
            })
            .await;
            assert_eq!(ice["data"]["turn_enabled"], false);
            assert_eq!(ice["data"]["ice_servers"].as_array().unwrap().len(), 1);
        }
    }
    finish(stop, task).await;
    result.expect("permission timeout must allow STUN-only JOIN after ten seconds");
    assert!(was_cancelled);
}

#[tokio::test]
async fn full_inbound_queue_cancels_pending_permission_without_granting_membership() {
    let (options, started, dropped) = pending_permission();
    let (stop, stats, address, task) = start(options).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    for _ in 0..=INBOUND_QUEUE_CAPACITY {
        let _ = client
            .send(Message::Text(
                serde_json::json!({
                    "route": 5901, "data": {},
                })
                .to_string()
                .into(),
            ))
            .await;
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    assert_eq!(stats.room_count().await, 0);
    finish(stop, task).await;
    disconnected.expect("full request queue cancels waiting permission check");
    assert!(was_cancelled);
    closed(&mut client).await;
}

#[tokio::test]
async fn inbound_byte_overflow_cancels_permission_before_the_frame_count_limit() {
    let (options, started, dropped) = pending_permission();
    let (stop, stats, address, task) = start(options).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let text = serde_json::json!({
        "route": 5901, "data": {"padding": "x".repeat(1024 * 1024)},
    })
    .to_string();
    // 五条均低于单消息上限，条数也远低于 32，但总字节已超过 4 MiB。
    for _ in 0..5 {
        if client
            .send(Message::Text(text.clone().into()))
            .await
            .is_err()
        {
            break;
        }
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    assert_eq!(stats.room_count().await, 0);
    finish(stop, task).await;
    disconnected.expect(
        "byte overflow disconnects without waiting for frame limit or authorization timeout",
    );
    assert!(
        was_cancelled,
        "byte overflow drops the pending permission future"
    );
    closed(&mut client).await;
}

fn sized_request(mut request: Value, bytes: usize) -> String {
    request["data"]["padding"] = Value::String(String::new());
    let overhead = request.to_string().len();
    request["data"]["padding"] = Value::String("x".repeat(bytes - overhead));
    let text = request.to_string();
    assert_eq!(text.len(), bytes);
    text
}

async fn large_pending_join(client: &mut Client) {
    let text = sized_request(
        serde_json::json!({
            "route": P2pRoutes::JOIN as i32,
            "data": {"game": "quoridor", "room": "shutdown-room",
                "name": "pending", "session_id": "pending-check"},
        }),
        1024 * 1024,
    );
    client.send(Message::Text(text.into())).await.unwrap();
}

#[tokio::test]
async fn active_join_counts_toward_inbound_budget_and_overflow_releases_connection() {
    let (mut options, started, dropped) = pending_permission();
    options.max_connections = 2;
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut client, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut peer, "peer").await;
    joined(&mut peer).await;
    large_pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    for bytes in [2 * 1024 * 1024, 1024 * 1024 + 1] {
        let text = sized_request(
            serde_json::json!({
                "route": 5901, "data": {},
            }),
            bytes,
        );
        let _ = client.send(Message::Text(text.into())).await;
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    if disconnected.is_ok() {
        assert_eq!(stats.state.lock().await.memberships.len(), 1);
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, "replacement").await;
        joined(&mut replacement).await;
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
    }
    finish(stop, task).await;
    disconnected.expect("active JOIN plus queued frames exceed byte limit by one byte");
    assert!(was_cancelled);
    closed(&mut client).await;
}

#[tokio::test]
async fn exact_inbound_byte_limit_remains_usable_after_permission_completes() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        move |_| {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                true
            })
        }
    }));
    let (stop, stats, address, task) = start(options).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    large_pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    for (route, bytes) in [(5901, 2 * 1024 * 1024), (5902, 1024 * 1024)] {
        let text = sized_request(
            serde_json::json!({
                "route": route, "data": {},
            }),
            bytes,
        );
        client.send(Message::Text(text.into())).await.unwrap();
    }
    // Pong 是流内屏障：收到它时，前面的两条大请求已被读取，鉴权仍挂起。
    client
        .send(Message::Ping(b"inbound-boundary".to_vec().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match client.next().await.unwrap().unwrap() {
                Message::Pong(payload) if payload.as_ref() == b"inbound-boundary" => break,
                Message::Close(_) => panic!("exact byte limit must not disconnect"),
                _ => {}
            }
        }
    })
    .await
    .expect("reader reaches the ping after enqueueing both requests");
    assert_eq!(stats.client_count(), 1);
    release.notify_one();
    joined(&mut client).await;
    for route in [5901, 5902] {
        let response = receive(&mut client, |value| value["route"] == route).await;
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    }
    // 前一批请求释放预算后，仍能接收一个完整的最大消息。
    let text = sized_request(
        serde_json::json!({
            "route": 5903, "data": {},
        }),
        MAX_SIGNALING_MESSAGE_BYTES,
    );
    client.send(Message::Text(text.into())).await.unwrap();
    let response = receive(&mut client, |value| value["route"] == 5903).await;
    assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    finish(stop, task).await;
}

#[tokio::test]
async fn disconnect_after_rejected_repeated_join_releases_existing_seat_and_notifies_peer() {
    let (options, _started, dropped) = pending_permission();
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut client, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut client, "first").await;
    joined(&mut client).await;
    join(&mut peer, "peer").await;
    joined(&mut peer).await;
    pending_join(&mut client).await;
    let response = receive(&mut client, |value| {
        value["route"] == P2pRoutes::JOIN as i32
    })
    .await;
    assert_eq!(response["code"], WsResponseCode::NO_PERMISSION as i32);
    client.close(None).await.unwrap();
    let notification = tokio::time::timeout(Duration::from_secs(1), async {
        receive(&mut peer, |value| {
            value["code"] == P2pWsCode::PEER_LEFT as i32
        })
        .await
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    if let Ok(event) = &notification {
        assert_eq!(event["data"]["peer_position"], 0);
        assert_eq!(stats.state.lock().await.memberships.len(), 1);
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, "replacement").await;
        joined(&mut replacement).await;
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
    }
    finish(stop, task).await;
    notification.expect("disconnect after rejected JOIN frees existing room seat");
    assert!(!was_cancelled, "rejected JOIN never starts permission work");
}

#[tokio::test]
async fn idle_timeout_cancels_permission_check_before_authorization_deadline() {
    let (options, started, dropped) = pending_permission();
    let (stop, stats, address, task) =
        start_with_idle_timeout(options, Duration::from_millis(100)).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    pending_join(&mut client).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let expired = tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let was_cancelled = dropped.load(Ordering::SeqCst);
    finish(stop, task).await;
    expired.expect("idle timeout applies while permission check is pending");
    assert!(was_cancelled);
    closed(&mut client).await;
}

#[tokio::test]
async fn requests_queued_during_permission_check_keep_their_order() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        move |_| {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                true
            })
        }
    }));
    let (stop, stats, address, task) = start(options).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut client, "queued").await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    for route in [P2pRoutes::LEAVE, P2pRoutes::NETWORK_RESULT] {
        client
            .send(Message::Text(
                serde_json::json!({
                    "route": route as i32, "data": {"direct": false},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
    }
    release.notify_one();
    let responses = tokio::time::timeout(Duration::from_secs(2), async {
        let mut responses = Vec::new();
        while responses.len() < 3 {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value.get("route").is_some() {
                    responses.push((
                        value["route"].as_i64().unwrap(),
                        value["code"].as_i64().unwrap(),
                    ));
                }
            }
        }
        responses
    })
    .await;
    let remaining_rooms = stats.room_count().await;
    finish(stop, task).await;
    assert_eq!(
        responses.unwrap(),
        vec![
            (P2pRoutes::JOIN as i64, WsResponseCode::JOINED as i64),
            (P2pRoutes::LEAVE as i64, WsResponseCode::OK as i64),
            (
                P2pRoutes::NETWORK_RESULT as i64,
                WsResponseCode::NOT_LOGIN as i64
            ),
        ]
    );
    assert_eq!(remaining_rooms, 0);
}
