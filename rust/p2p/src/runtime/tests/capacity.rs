use super::*;

fn options(limit: usize) -> P2pRuntimeOptions {
    P2pRuntimeOptions {
        max_connections: limit,
        ..P2pRuntimeOptions::default()
    }
}

async fn client_count(stats: &P2pRuntimeStats, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("connection count reaches expected value");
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

#[tokio::test]
async fn pending_handshake_occupies_capacity_and_disconnect_releases_it() {
    let (stop, stats, address, task) = start(options(1)).await;
    let stalled = TcpStream::connect(address).await.unwrap();
    client_count(&stats, 1).await;
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        connect_async(format!("ws://{address}")),
    )
    .await;
    let refused = matches!(&result, Ok(Err(_)));
    if refused {
        assert_eq!(stats.client_count(), 1);
        assert_eq!(stats.room_count().await, 0);
        drop(stalled);
        client_count(&stats, 0).await;
        let (mut replacement, _) = connect_async(format!("ws://{address}")).await.unwrap();
        join(&mut replacement, "replacement").await;
        joined(&mut replacement).await;
    }
    finish(stop, task).await;
    assert!(
        refused,
        "capacity must reject excess connections before WebSocket handshake"
    );
}

#[tokio::test]
async fn full_listener_preserves_existing_peers_and_accepts_replacement_after_disconnect() {
    let (stop, stats, address, task) = start(options(2)).await;
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    join(&mut peer, "peer").await;
    joined(&mut peer).await;
    let results = futures_util::future::join_all(
        (0..8).map(|_| tokio::time::timeout(Duration::from_secs(1), connect_async(&url))),
    )
    .await;
    let refused = results.iter().all(|result| matches!(result, Ok(Err(_))));
    if refused {
        assert_eq!(stats.client_count(), 2);
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
        first.close(None).await.unwrap();
        client_count(&stats, 1).await;
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, "replacement").await;
        joined(&mut replacement).await;
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
    }
    finish(stop, task).await;
    assert!(
        refused,
        "parallel connection attempts may not exceed the capacity"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_arrivals_never_exceed_capacity() {
    let (stop, stats, address, task) = start(options(3)).await;
    let url = format!("ws://{address}");
    let results = futures_util::future::join_all(
        (0..16).map(|_| tokio::time::timeout(Duration::from_secs(2), connect_async(&url))),
    )
    .await;
    let admitted = results
        .iter()
        .filter(|result| matches!(result, Ok(Ok(_))))
        .count();
    let refused = results
        .iter()
        .filter(|result| matches!(result, Ok(Err(_))))
        .count();
    let observed = stats.client_count();
    if admitted == 3 && refused == 13 {
        drop(results);
        client_count(&stats, 0).await;
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, "replacement").await;
        joined(&mut replacement).await;
    }
    finish(stop, task).await;
    assert_eq!(admitted, 3);
    assert_eq!(
        refused, 13,
        "excess clients are rejected rather than left waiting"
    );
    assert_eq!(observed, 3);
}

#[tokio::test]
async fn failed_handshake_releases_its_capacity() {
    use tokio::io::AsyncWriteExt;
    let (stop, stats, address, task) = start(options(1)).await;
    let mut malformed = TcpStream::connect(address).await.unwrap();
    client_count(&stats, 1).await;
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES - 1
    );
    malformed
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    client_count(&stats, 0).await;
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut client, "healthy").await;
    joined(&mut client).await;
    finish(stop, task).await;
}

#[tokio::test]
async fn expired_handshake_releases_capacity_for_a_new_client() {
    let (stop, stats, address, task) = start(options(1)).await;
    let stalled = TcpStream::connect(address).await.unwrap();
    client_count(&stats, 1).await;
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES - 1
    );
    let expired = tokio::time::timeout(Duration::from_secs(12), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if expired.is_ok() {
        assert_eq!(
            stats.handshake_slots.available_permits(),
            MAX_CONCURRENT_HANDSHAKES
        );
        let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
        join(&mut client, "healthy").await;
        joined(&mut client).await;
    }
    finish(stop, task).await;
    expired.expect("handshake deadline returns the connection slot");
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
    drop(stalled);
}

#[tokio::test]
async fn pending_permission_occupies_capacity_and_cancellation_releases_it() {
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut options = options(1);
    options.turn_permission_checker = Some(Arc::new({
        let started = Arc::clone(&started);
        let cancelled = Arc::clone(&cancelled);
        move |session| {
            let started = Arc::clone(&started);
            let cancelled = Arc::clone(&cancelled);
            Box::pin(async move {
                if session.as_deref() == Some("pending") {
                    let _guard = PermissionGuard(cancelled);
                    started.notify_one();
                    std::future::pending().await
                } else {
                    true
                }
            })
        }
    }));
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut pending, _) = connect_async(&url).await.unwrap();
    pending
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::JOIN as i32,
                "data": {"game": "quoridor", "room": "shutdown-room", "name": "pending",
                    "session_id": "pending"},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let rejected = tokio::time::timeout(Duration::from_secs(1), connect_async(&url)).await;
    let refused = matches!(&rejected, Ok(Err(_)));
    drop(pending);
    client_count(&stats, 0).await;
    assert!(cancelled.load(Ordering::SeqCst));
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "replacement").await;
    joined(&mut replacement).await;
    finish(stop, task).await;
    assert!(refused, "pending authorization consumes a connection slot");
}

#[tokio::test]
async fn permission_panic_returns_capacity_without_stopping_listener() {
    let mut options = options(1);
    options.turn_permission_checker = Some(Arc::new(|session| {
        Box::pin(async move {
            assert_ne!(session.as_deref(), Some("panic"), "test permission panic");
            true
        })
    }));
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut panicking, _) = connect_async(&url).await.unwrap();
    panicking
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::JOIN as i32,
                "data": {"game": "quoridor", "room": "shutdown-room", "name": "panic",
                    "session_id": "panic"},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    client_count(&stats, 0).await;
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "replacement").await;
    joined(&mut replacement).await;
    finish(stop, task).await;
    closed(&mut panicking).await;
}

#[tokio::test]
async fn zero_capacity_fails_before_announcing_readiness() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_stop, signal) = watch::channel(false);
    let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
    let result = run_p2p_listener_until_stopped_with_options(
        listener,
        ice_config(),
        Duration::from_secs(60),
        Duration::from_secs(60),
        signal,
        Some(ready),
        options(0),
    )
    .await;
    let error = match result {
        Ok(_) => panic!("zero capacity must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("max_connections"));
    assert!(matches!(
        ready_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    assert!(TcpStream::connect(address).await.is_err());
}
