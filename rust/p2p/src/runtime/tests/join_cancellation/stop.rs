use super::*;

#[tokio::test]
async fn stopped_connection_does_not_start_queued_permission_work() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let calls = Arc::new(AtomicUsize::new(0));
    let options = Arc::new(P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let calls = calls.clone();
        move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { true })
        }
    })));
    let (disconnect, _) = watch::channel(false);
    let (sender, mut receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let (_stop, signal) = watch::channel(true);
    let sender = sender.with_stop_signal(signal);
    let mut needs_leave = false;
    deliver(
        handle_request(
            &state,
            &ice_config(),
            &options,
            7,
            sender,
            WsRequest {
                route: P2pRoutes::JOIN as i32,
                data: serde_json::to_value(request()).unwrap(),
            },
            &mut needs_leave,
        )
        .await,
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!needs_leave);
    assert!(state.lock().await.rooms.is_empty());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn stop_during_commit_lock_wait_rejects_the_join_without_claiming_a_seat() {
    for close_stop_channel in [false, true] {
        let state = Arc::new(Mutex::new(SignalingState::default()));
        let held = Arc::new(std::sync::Mutex::new(None));
        let options = Arc::new(P2pRuntimeOptions::turn_permission_gated(Arc::new({
            let state = state.clone();
            let held = held.clone();
            move |_| {
                *held.lock().unwrap() = Some(state.clone().try_lock_owned().unwrap());
                Box::pin(async { true })
            }
        })));
        let (disconnect, _) = watch::channel(false);
        let (stop, signal) = watch::channel(false);
        let (sender, mut receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
        let sender = sender.with_stop_signal(signal);
        let ice = ice_config();
        let pending = join_room(&state, &ice, &options, 7, sender, request());
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        if close_stop_channel {
            drop(stop);
        } else {
            stop.send_replace(true);
        }
        drop(held.lock().unwrap().take());
        deliver(
            tokio::time::timeout(Duration::from_secs(2), &mut pending)
                .await
                .unwrap(),
        );
        let state = state.lock().await;
        assert!(state.rooms.is_empty());
        assert!(state.memberships.is_empty());
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn cancelled_pending_requests_do_not_forward_signals_or_change_network_state() {
    for close_stop_channel in [false, true] {
        for route in [
            P2pRoutes::SIGNAL,
            P2pRoutes::NETWORK_RESULT,
            P2pRoutes::REFRESH_ICE_CONFIG,
            P2pRoutes::LEAVE,
        ] {
            let state = Arc::new(Mutex::new(SignalingState::default()));
            let ice = ice_config();
            let options = Arc::new(P2pRuntimeOptions::default());
            let (stop, signal) = watch::channel(false);
            let (disconnect, _) = watch::channel(false);
            let (sender, mut receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
            let sender = sender.with_stop_signal(signal);
            let (disconnect, _) = watch::channel(false);
            let (other, mut other_receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
            for (session, output) in [(1, sender.clone()), (2, other)] {
                let mut join = request();
                join.name = format!("p{session}");
                deliver(join_room(&state, &ice, &options, session, output, join).await);
            }
            while receiver.try_recv().is_ok() {}
            while other_receiver.try_recv().is_ok() {}
            let held = state.lock().await;
            let mut needs_leave = true;
            let pending = handle_request(
                &state,
                &ice,
                &options,
                1,
                sender,
                WsRequest {
                    route: route as i32,
                    data: match route {
                        P2pRoutes::SIGNAL => {
                            serde_json::json!({"target_position":1, "kind":P2pSignalKind::OFFER, "sdp":"cancelled offer"})
                        }
                        P2pRoutes::NETWORK_RESULT => serde_json::json!({"direct":true}),
                        _ => serde_json::json!({}),
                    },
                },
                &mut needs_leave,
            );
            tokio::pin!(pending);
            assert!(futures_util::poll!(&mut pending).is_pending());
            if close_stop_channel {
                drop(stop);
            } else {
                stop.send_replace(true);
            }
            drop(held);
            deliver(
                tokio::time::timeout(Duration::from_secs(2), &mut pending)
                    .await
                    .unwrap(),
            );
            let state = state.lock().await;
            assert_eq!(state.memberships.len(), 2);
            let room = state.rooms.values().next().unwrap();
            assert!(!room.turn_offered);
            assert!(
                room.peers
                    .iter()
                    .flatten()
                    .all(|peer| peer.direct_result.is_none())
            );
            assert!(
                receiver.try_recv().is_err(),
                "{route:?}: no cancelled response"
            );
            assert!(
                other_receiver.try_recv().is_err(),
                "{route:?}: no cancelled peer notification"
            );
        }
    }
}

#[tokio::test]
async fn permission_that_requests_stop_before_returning_cannot_announce_a_phantom_peer() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let ice = Arc::new(ice_config());
    let (disconnect, _) = watch::channel(false);
    let (owner, mut owner_events) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let mut owner_join = request();
    owner_join.name = "owner".into();
    deliver(
        join_room(
            &state,
            &ice,
            &Arc::new(P2pRuntimeOptions::default()),
            1,
            owner,
            owner_join,
        )
        .await,
    );
    while owner_events.try_recv().is_ok() {}

    let (stop, signal) = watch::channel(false);
    let calls = Arc::new(AtomicUsize::new(0));
    let options = Arc::new(P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let calls = calls.clone();
        move |_| {
            let stop = stop.clone();
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                // 同一次 poll 中触发停止并返回 Ready；外层 select 的停止分支已经检查过。
                stop.send_replace(true);
                true
            })
        }
    })));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let client = tokio::spawn(async move {
        let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
        client
            .send(Message::Text(
                serde_json::json!({
                    "route": P2pRoutes::JOIN as i32,
                    "data": {"game":"quoridor", "room":"shutdown-room", "name":"cancelled"},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        client
    });
    let (stream, peer) = listener.accept().await.unwrap();
    let budgets = state.lock().await.queue_budgets.clone();
    tokio::time::timeout(
        Duration::from_secs(2),
        handle_connection(
            stream,
            peer,
            2,
            state.clone(),
            ice,
            options,
            budgets,
            Duration::from_secs(30),
            Duration::from_secs(20),
            signal,
            Arc::new(tokio::sync::Semaphore::new(1))
                .try_acquire_owned()
                .unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let _client = client.await.unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let state = state.lock().await;
    assert_eq!(state.memberships.len(), 1);
    assert_eq!(state.rooms.len(), 1);
    assert!(
        owner_events.try_recv().is_err(),
        "a JOIN completed after stop must not send ICE, pairing, start or leave events"
    );
}
