use super::*;

#[path = "join_cancellation/stop.rs"]
mod stop;

fn request() -> WsP2pJoinRequest {
    WsP2pJoinRequest {
        request_id: None,
        game: "quoridor".into(),
        room: "shutdown-room".into(),
        name: "cancelled".into(),
        session_id: None,
    }
}

#[tokio::test]
async fn disconnected_join_does_not_start_permission_work_or_create_a_room() {
    let calls = Arc::new(AtomicUsize::new(0));
    let options = Arc::new(P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let calls = calls.clone();
        move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { true })
        }
    })));
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let (disconnect, _) = watch::channel(true);
    let (sender, _receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    deliver(join_room(&state, &ice_config(), &options, 7, sender, request()).await);
    let state = state.lock().await;
    assert!(
        state.memberships.is_empty(),
        "cancelled JOIN must not acquire a seat"
    );
    assert!(state.rooms.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn permission_completion_after_disconnect_does_not_commit_a_join() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let (disconnect, _) = watch::channel(false);
    let (sender, _receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let options = Arc::new(P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let sender = sender.clone();
        move |_| {
            let sender = sender.clone();
            Box::pin(async move {
                // 模拟权限 Future 在同一次 poll 返回时，writer 已标记断线。
                assert!(
                    sender
                        .send(Message::Text("x".repeat(MAX_OUTBOUND_BYTES + 1).into()))
                        .is_err()
                );
                true
            })
        }
    })));
    deliver(join_room(&state, &ice_config(), &options, 7, sender, request()).await);
    let state = state.lock().await;
    assert!(
        state.memberships.is_empty(),
        "permission completion must recheck disconnect before commit"
    );
    assert!(state.rooms.is_empty());
}

#[tokio::test(start_paused = true)]
async fn request_deadline_during_permission_check_never_commits_a_seat() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let (disconnect, _) = watch::channel(false);
    let (sender, mut receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let deadline = request_deadline::RequestDeadline::from_enqueue(tokio::time::Instant::now());
    let options = Arc::new(P2pRuntimeOptions::turn_permission_gated(Arc::new(|_| {
        Box::pin(async {
            // 权限查询只用一秒，但请求已排队 29 秒。
            tokio::time::advance(Duration::from_secs(1)).await;
            true
        })
    })));
    tokio::time::advance(Duration::from_secs(29)).await;
    deliver(
        join_room(
            &state,
            &ice_config(),
            &options,
            7,
            sender.with_request_deadline(Some(deadline)),
            request(),
        )
        .await,
    );
    let state = state.lock().await;
    assert!(state.memberships.is_empty());
    assert!(state.rooms.is_empty());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn closed_output_receiver_does_not_admit_a_join() {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let (disconnect, _) = watch::channel(false);
    let (sender, receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    drop(receiver);
    deliver(
        join_room(
            &state,
            &ice_config(),
            &Arc::new(P2pRuntimeOptions::default()),
            7,
            sender,
            request(),
        )
        .await,
    );
    let state = state.lock().await;
    assert!(
        state.memberships.is_empty(),
        "a closed output cannot receive JOINED"
    );
    assert!(state.rooms.is_empty());
}

#[tokio::test]
async fn disconnect_while_waiting_for_the_commit_lock_does_not_admit_a_join() {
    commit_lock_wait(Some(false)).await;
}

#[tokio::test]
async fn output_closure_while_waiting_for_the_commit_lock_does_not_admit_a_join() {
    commit_lock_wait(Some(true)).await;
}

#[tokio::test]
async fn live_join_waiting_for_the_commit_lock_still_succeeds() {
    commit_lock_wait(None).await;
}

async fn commit_lock_wait(close_output: Option<bool>) {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let held = Arc::new(std::sync::Mutex::new(None));
    let options = Arc::new(P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let state = state.clone();
        let held = held.clone();
        move |_| {
            // 精确停在权限查询结束后的提交锁等待，避免靠 sleep 猜测时序。
            *held.lock().unwrap() = Some(state.clone().try_lock_owned().unwrap());
            Box::pin(async { true })
        }
    })));
    let (disconnect, _) = watch::channel(false);
    let (sender, receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect.clone());
    let ice = ice_config();
    let pending = join_room(&state, &ice, &options, 7, sender, request());
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    assert!(state.try_lock().is_err());
    match close_output {
        Some(true) => drop(receiver),
        Some(false) => {
            disconnect.send_replace(true);
        }
        None => {}
    }
    drop(held.lock().unwrap().take().unwrap());
    let dispatch = tokio::time::timeout(Duration::from_secs(2), &mut pending)
        .await
        .unwrap();
    deliver(dispatch);
    let state = state.lock().await;
    let admitted = usize::from(close_output.is_none());
    assert_eq!(
        state.memberships.len(),
        admitted,
        "commit must use current connection liveness"
    );
    assert_eq!(state.rooms.len(), admitted);
}

#[tokio::test]
async fn websocket_permission_completion_after_disconnect_does_not_notify_a_phantom_peer() {
    let cancel_sender = Arc::new(std::sync::Mutex::new(None::<Sender>));
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let cancel_sender = cancel_sender.clone();
        move |_| {
            let sender = cancel_sender.lock().unwrap().take();
            Box::pin(async move {
                if let Some(sender) = sender {
                    assert!(
                        sender
                            .send(Message::Text("x".repeat(MAX_OUTBOUND_BYTES + 1).into()))
                            .is_err()
                    );
                }
                true
            })
        }
    }));
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut owner, _) = connect_async(&url).await.unwrap();
    join(&mut owner, "owner").await;
    joined(&mut owner).await;
    let (mut candidate, _) = connect_async(&url).await.unwrap();
    join(&mut candidate, "candidate").await;
    joined(&mut candidate).await;
    let sender = stats
        .state
        .lock()
        .await
        .rooms
        .values()
        .next()
        .unwrap()
        .peers[1]
        .as_ref()
        .unwrap()
        .sender
        .clone();
    candidate
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::LEAVE as i32, "data": {},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    receive(&mut candidate, |value| {
        value["route"] == P2pRoutes::LEAVE as i32
    })
    .await;
    receive(&mut owner, |value| {
        value["code"] == P2pWsCode::PEER_LEFT as i32
    })
    .await;
    *cancel_sender.lock().unwrap() = Some(sender);
    join(&mut candidate, "cancelled").await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled connection is cleaned");
    // 未知路由响应是同一发送队列的屏障；之前不应存在幽灵配对事件。
    owner
        .send(Message::Text(
            serde_json::json!({
                "route": 5901, "data": {},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let events = tokio::time::timeout(Duration::from_secs(2), async {
        let mut events = Vec::new();
        loop {
            if let Message::Text(text) = owner.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["route"] == 5901 {
                    break events;
                }
                events.push(value);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(stats.state.lock().await.memberships.len(), 1);
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "replacement").await;
    joined(&mut replacement).await;
    let pair = receive(&mut owner, |value| {
        value["code"] == P2pWsCode::PEER_STATE as i32
    })
    .await;
    assert_eq!(pair["data"]["peer_name"], "replacement");
    finish(stop, task).await;
    assert!(
        events.is_empty(),
        "cancelled admission must not send ICE/PEER_STATE/PEER_LEFT: {events:?}"
    );
}
