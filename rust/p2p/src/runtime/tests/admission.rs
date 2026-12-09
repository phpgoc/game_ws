use super::*;

fn counted_permission() -> (P2pRuntimeOptions, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let (mut options, _started, dropped) = pending_permission();
    let checker = options.turn_permission_checker.take().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    options.turn_permission_checker = Some(Arc::new({
        let calls = Arc::clone(&calls);
        move |session| {
            calls.fetch_add(1, Ordering::SeqCst);
            checker(session)
        }
    }));
    (options, calls, dropped)
}

#[tokio::test]
async fn repeated_join_is_rejected_without_starting_permission_lookup() {
    let (options, calls, dropped) = counted_permission();
    let (stop, stats, address, task) = start(options).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut client, "first").await;
    joined(&mut client).await;

    pending_join(&mut client).await;
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        receive(&mut client, |value| {
            value["route"] == P2pRoutes::JOIN as i32
        }),
    )
    .await;
    assert_eq!(stats.room_count().await, 1);
    finish(stop, task).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        !dropped.load(Ordering::SeqCst),
        "repeated JOIN must not construct or poll permission work"
    );
    assert_eq!(
        response.expect("repeated JOIN is rejected before permission timeout")["code"],
        WsResponseCode::NO_PERMISSION as i32,
    );
}

#[tokio::test]
async fn pairing_id_exhaustion_rejects_the_second_join_without_mutating_the_room() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();

    join(&mut first, "first").await;
    joined(&mut first).await;
    stats.state.lock().await.next_pairing_id = u64::MAX;

    join(&mut second, "second").await;
    let rejected = receive(&mut second, |value| {
        value["route"] == P2pRoutes::JOIN as i32
    })
    .await;
    assert_eq!(rejected["code"], WsResponseCode::NO_PERMISSION as i32);
    {
        let state = stats.state.lock().await;
        assert_eq!(state.memberships.len(), 1);
        assert_eq!(state.rooms.len(), 1);
        let room = state.rooms.values().next().unwrap();
        assert_eq!(room.peers.iter().flatten().count(), 1);
        assert_eq!(room.pairing_id, None);
    }

    stats.state.lock().await.next_pairing_id = 0;
    join(&mut second, "second").await;
    joined(&mut second).await;
    let peer_state = receive(&mut first, |value| {
        value["code"] == P2pWsCode::PEER_STATE as i32
    })
    .await;
    assert_eq!(peer_state["data"]["pairing_id"], "1");
    assert_eq!(stats.state.lock().await.memberships.len(), 2);
    finish(stop, task).await;
}

#[tokio::test]
async fn full_room_is_rejected_without_permission_lookup_and_allows_retry() {
    let (options, calls, dropped) = counted_permission();
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    join(&mut second, "second").await;
    joined(&mut second).await;
    let (mut third, _) = connect_async(&url).await.unwrap();

    pending_join(&mut third).await;
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        receive(&mut third, |value| value["route"] == P2pRoutes::JOIN as i32),
    )
    .await;
    if let Ok(response) = &response {
        assert_eq!(response["code"], WsResponseCode::ROOM_FULL as i32);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
        second.close(None).await.unwrap();
        receive(&mut first, |value| {
            value["code"] == P2pWsCode::PEER_LEFT as i32
        })
        .await;
        join(&mut third, "retry").await;
        joined(&mut third).await;
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
        assert_eq!(stats.room_count().await, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
    finish(stop, task).await;
    assert!(
        !dropped.load(Ordering::SeqCst),
        "full-room JOIN must not start permission work"
    );
    response.expect("full room is rejected before permission timeout");
}

#[tokio::test]
async fn room_capacity_is_rechecked_after_permission_lookup() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        move |session| {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            Box::pin(async move {
                if session.as_deref() == Some("pending-check") {
                    started.notify_one();
                    release.notified().await;
                }
                true
            })
        }
    }));
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut pending, _) = connect_async(&url).await.unwrap();
    pending_join(&mut pending).await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    assert_eq!(stats.room_count().await, 0);
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    join(&mut second, "second").await;
    joined(&mut second).await;

    release.notify_one();
    let response = receive(&mut pending, |value| {
        value["route"] == P2pRoutes::JOIN as i32
    })
    .await;
    assert_eq!(response["code"], WsResponseCode::ROOM_FULL as i32);
    assert_eq!(stats.state.lock().await.memberships.len(), 2);
    assert_eq!(stats.room_count().await, 1);
    finish(stop, task).await;
}
