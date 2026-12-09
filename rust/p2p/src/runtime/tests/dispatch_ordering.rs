use super::*;

fn ice() -> IceServiceConfig {
    IceServiceConfig::new(
        vec!["stun:127.0.0.1:3478".into()],
        vec!["turn:127.0.0.1:3478?transport=udp".into()],
        "ordered-p2p-test-secret".into(),
        600,
    )
    .unwrap()
}

fn join(name: &str) -> WsP2pJoinRequest {
    WsP2pJoinRequest {
        request_id: None,
        game: "quoridor".into(),
        room: "ordered-room".into(),
        name: name.into(),
        session_id: None,
    }
}

async fn paired() -> (
    Arc<Mutex<SignalingState>>,
    Sender,
    tokio::sync::mpsc::Receiver<QueuedMessage>,
    tokio::sync::mpsc::Receiver<QueuedMessage>,
) {
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let options = Arc::new(P2pRuntimeOptions::default());
    let (disconnect, _) = watch::channel(false);
    let (first, mut first_rx) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let (disconnect, _) = watch::channel(false);
    let (second, mut second_rx) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    deliver(join_room(&state, &ice(), &options, 1, first.clone(), join("first")).await);
    deliver(join_room(&state, &ice(), &options, 2, second, join("second")).await);
    while first_rx.try_recv().is_ok() {}
    while second_rx.try_recv().is_ok() {}
    (state, first, first_rx, second_rx)
}

#[tokio::test]
async fn leave_keeps_state_locked_until_peer_left_is_queued() {
    let (state, _, mut first_rx, _second_rx) = paired().await;
    let deliveries = leave_room(&state, 2).await;
    let ordered = state.try_lock().is_err();
    deliver(deliveries);
    assert!(state.try_lock().is_ok(), "dispatch releases the state lock");
    let event: Value =
        serde_json::from_str(&first_rx.try_recv().unwrap().message.into_text().unwrap()).unwrap();
    assert_eq!(event["code"], P2pWsCode::PEER_LEFT as i32);
    assert!(
        ordered,
        "replacement JOIN must wait for PEER_LEFT to be queued"
    );
}

#[tokio::test]
async fn join_keeps_state_locked_until_peer_state_is_queued() {
    let (state, _, mut first_rx, _second_rx) = paired().await;
    deliver(leave_room(&state, 2).await);
    while first_rx.try_recv().is_ok() {}
    let options = Arc::new(P2pRuntimeOptions::default());
    let (disconnect, _) = watch::channel(false);
    let (replacement, _rx) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let deliveries = join_room(
        &state,
        &ice(),
        &options,
        3,
        replacement,
        join("replacement"),
    )
    .await;
    let ordered = state.try_lock().is_err();
    deliver(deliveries);
    assert!(state.try_lock().is_ok());
    assert!(
        ordered,
        "a later LEAVE cannot overtake the preceding PEER_STATE"
    );
}

#[tokio::test]
async fn network_result_keeps_state_locked_until_start_state_is_queued() {
    let (state, sender, _rx, _second_rx) = paired().await;
    let deliveries = report_network_result(
        &state,
        &ice(),
        &P2pRuntimeOptions::default(),
        1,
        sender,
        WsP2pNetworkResultRequest {
            request_id: None,
            pairing_id: None,
            direct: true,
        },
    )
    .await;
    let ordered = state.try_lock().is_err();
    deliver(deliveries);
    assert!(state.try_lock().is_ok());
    assert!(
        ordered,
        "a later network report cannot overtake START_STATE"
    );
}

#[tokio::test]
async fn signal_keeps_state_locked_until_the_selected_peers_message_is_queued() {
    let (state, sender, _rx, _second_rx) = paired().await;
    let deliveries = forward_signal(
        &state,
        1,
        sender,
        WsP2pSignalRequest {
            request_id: None,
            pairing_id: None,
            target_position: 1,
            kind: P2pSignalKind::OFFER,
            sdp: Some("v=0".into()),
            candidate: None,
            sdp_mid: None,
            sdp_m_line_index: None,
            username_fragment: None,
        },
    )
    .await;
    let ordered = state.try_lock().is_err();
    deliver(deliveries);
    assert!(state.try_lock().is_ok());
    assert!(
        ordered,
        "LEAVE must not overtake a signal captured for that pairing"
    );
}

#[tokio::test]
async fn refreshed_ice_keeps_state_locked_until_its_pairing_config_is_queued() {
    let (state, sender, _rx, _second_rx) = paired().await;
    let deliveries = refresh_ice_config(&state, &ice(), 1, sender, None).await;
    let ordered = state.try_lock().is_err();
    deliver(deliveries);
    assert!(state.try_lock().is_ok());
    assert!(
        ordered,
        "LEAVE must not overtake ICE captured for that pairing"
    );
}

#[tokio::test]
async fn ordered_dispatch_preserves_request_ids_without_annotating_peer_events() {
    let (state, sender, mut first_rx, mut second_rx) = paired().await;
    let mut dispatch = report_network_result(
        &state,
        &ice(),
        &P2pRuntimeOptions::default(),
        1,
        sender,
        WsP2pNetworkResultRequest {
            request_id: Some("network-1".into()),
            pairing_id: None,
            direct: true,
        },
    )
    .await;
    annotate_request_id(
        &mut dispatch,
        P2pRoutes::NETWORK_RESULT as i32,
        request_id_from_data(&serde_json::json!({
            "request_id": "network-1",
        }))
        .as_deref(),
    );
    deliver(dispatch);
    let own = drain(&mut first_rx);
    let peer = drain(&mut second_rx);
    assert_eq!(own.len(), 2);
    assert_eq!(own[0]["request_id"], "network-1");
    assert!(own[1].get("request_id").is_none());
    assert_eq!(peer.len(), 1);
    assert!(peer[0].get("request_id").is_none());
    assert_eq!(peer[0]["data"]["state"], P2pStartState::DIRECT as i32);
}

#[tokio::test]
async fn replacement_waits_and_receives_peer_state_only_after_old_peer_left() {
    let (state, _, mut first_rx, _second_rx) = paired().await;
    let leaving = leave_room(&state, 2).await;
    let options = Arc::new(P2pRuntimeOptions::default());
    let ice = ice();
    let (disconnect, _) = watch::channel(false);
    let (replacement, mut replacement_rx) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let joining = join_room(&state, &ice, &options, 3, replacement, join("replacement"));
    tokio::pin!(joining);
    assert!(futures_util::poll!(&mut joining).is_pending());
    assert!(first_rx.try_recv().is_err());
    deliver(leaving);
    deliver(
        tokio::time::timeout(Duration::from_secs(1), joining)
            .await
            .unwrap(),
    );
    let events = drain(&mut first_rx);
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["code"], P2pWsCode::PEER_LEFT as i32);
    assert_eq!(events[1]["code"], P2pWsCode::ICE_CONFIG as i32);
    assert_eq!(events[2]["code"], P2pWsCode::PEER_STATE as i32);
    assert_eq!(events[2]["data"]["peer_name"], "replacement");
    assert_eq!(
        events[3]["data"]["state"],
        P2pStartState::WAITING_NETWORK as i32
    );
    let joined = drain(&mut replacement_rx);
    assert_eq!(joined[0]["code"], WsResponseCode::JOINED as i32);
    assert_eq!(state.lock().await.memberships.len(), 2);
}

#[tokio::test]
async fn a_full_queue_does_not_prevent_the_other_peer_receiving_committed_state() {
    let (state, first, mut first_rx, mut second_rx) = paired().await;
    let dispatch = report_network_result(
        &state,
        &ice(),
        &P2pRuntimeOptions::default(),
        1,
        first.clone(),
        WsP2pNetworkResultRequest {
            request_id: None,
            pairing_id: None,
            direct: true,
        },
    )
    .await;
    // 先提交状态，再模拟请求者队列溢出；已提交通知仍须送给另一位玩家。
    while first.send(Message::Ping(Vec::new().into())).is_ok() {}
    deliver(dispatch);
    let events = drain(&mut second_rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["code"], P2pWsCode::START_STATE as i32);
    assert_eq!(events[0]["data"]["state"], P2pStartState::DIRECT as i32);
    assert!(state.try_lock().is_ok());
    assert_eq!(drain_controls(&mut first_rx), OUTBOUND_QUEUE_CAPACITY);
}

fn drain(receiver: &mut tokio::sync::mpsc::Receiver<QueuedMessage>) -> Vec<Value> {
    let mut events = Vec::new();
    while let Ok(frame) = receiver.try_recv() {
        events.push(serde_json::from_str(&frame.message.into_text().unwrap()).unwrap());
    }
    events
}

fn drain_controls(receiver: &mut tokio::sync::mpsc::Receiver<QueuedMessage>) -> usize {
    let mut count = 0;
    while let Ok(frame) = receiver.try_recv() {
        assert!(matches!(frame.message, Message::Ping(_)));
        count += 1;
    }
    count
}
