use super::*;

async fn report(client: &mut Client, direct: bool) -> Value {
    client
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::NETWORK_RESULT as i32,
                "data": {"direct": direct},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    receive(client, |value| {
        value["route"] == P2pRoutes::NETWORK_RESULT as i32
    })
    .await
}

async fn send_for_pair(client: &mut Client, route: P2pRoutes, data: Value) -> Value {
    client
        .send(Message::Text(
            serde_json::json!({"route": route as i32, "data": data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    receive(client, |value| value["route"] == route as i32).await
}

#[tokio::test]
async fn replacement_pair_rejects_in_flight_messages_for_the_previous_peer() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    join(&mut second, "second").await;
    joined(&mut second).await;
    let previous = receive(&mut first, |value| {
        value["code"] == P2pWsCode::PEER_STATE as i32
    })
    .await;
    let old_id = previous["data"]["pairing_id"]
        .as_str()
        .unwrap_or("previous");
    second.close(None).await.unwrap();
    receive(&mut first, |value| {
        value["code"] == P2pWsCode::PEER_LEFT as i32
    })
    .await;

    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "replacement").await;
    joined(&mut replacement).await;
    let current = receive(&mut first, |value| {
        value["code"] == P2pWsCode::PEER_STATE as i32
    })
    .await;
    let current_event = receive(&mut replacement, |value| {
        value["code"] == P2pWsCode::PEER_STATE as i32
    })
    .await;
    for (route, data) in [
        (
            P2pRoutes::NETWORK_RESULT,
            serde_json::json!({"pairing_id": old_id, "direct": true}),
        ),
        (
            P2pRoutes::SIGNAL,
            serde_json::json!({
                "pairing_id": old_id, "target_position": 1, "kind": P2pSignalKind::OFFER, "sdp": "previous offer"
            }),
        ),
        (
            P2pRoutes::REFRESH_ICE_CONFIG,
            serde_json::json!({"pairing_id": old_id}),
        ),
    ] {
        let rejected = send_for_pair(&mut first, route, data).await;
        assert_eq!(rejected["code"], WsResponseCode::NO_PERMISSION as i32);
    }
    {
        let state = stats.state.lock().await;
        let room = state.rooms.values().next().unwrap();
        assert!(!room.turn_offered);
        assert!(
            room.peers
                .iter()
                .flatten()
                .all(|p| p.direct_result.is_none())
        );
    }

    assert!(previous["data"]["pairing_id"].is_string());
    let new_id = current["data"]["pairing_id"]
        .as_str()
        .expect("fresh pairing ID");
    assert_ne!(old_id, new_id);
    assert_eq!(current_event["data"]["pairing_id"], new_id);
    let accepted = send_for_pair(&mut first, P2pRoutes::SIGNAL, serde_json::json!({
        "pairing_id": new_id, "target_position": 1, "kind": P2pSignalKind::OFFER, "sdp": "current offer"
    })).await;
    assert_eq!(accepted["code"], WsResponseCode::OK as i32);
    let signal = receive(&mut replacement, |value| {
        value["code"] == P2pWsCode::SIGNAL as i32
    })
    .await;
    assert_eq!(signal["data"]["sdp"], "current offer");
    for client in [&mut first, &mut replacement] {
        let accepted = send_for_pair(
            client,
            P2pRoutes::NETWORK_RESULT,
            serde_json::json!({
                "pairing_id": new_id, "direct": false
            }),
        )
        .await;
        assert_eq!(accepted["code"], WsResponseCode::OK as i32);
    }
    let accepted = send_for_pair(
        &mut first,
        P2pRoutes::REFRESH_ICE_CONFIG,
        serde_json::json!({"pairing_id": new_id}),
    )
    .await;
    assert_eq!(accepted["code"], WsResponseCode::OK as i32);
    let refreshed = receive(&mut first, |value| {
        value["code"] == P2pWsCode::ICE_CONFIG as i32
    })
    .await;
    assert_eq!(refreshed["data"]["turn_enabled"], true);
    finish(stop, task).await;
}

#[tokio::test]
async fn unpaired_network_result_is_rejected_without_affecting_new_peer() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    let premature = report(&mut first, false).await;
    let (mut second, _) = connect_async(&url).await.unwrap();
    join(&mut second, "second").await;
    joined(&mut second).await;
    let response = report(&mut second, false).await;
    assert_eq!(response["code"], WsResponseCode::OK as i32);
    let state = receive(&mut second, |value| {
        value["code"] == P2pWsCode::START_STATE as i32
    })
    .await;
    let turn_offered = {
        let state = stats.state.lock().await;
        state.rooms.values().next().unwrap().turn_offered
    };
    finish(stop, task).await;
    assert_eq!(premature["code"], WsResponseCode::NO_PERMISSION as i32);
    assert_eq!(
        state["data"]["state"],
        P2pStartState::WAITING_NETWORK as i32
    );
    assert!(
        !turn_offered,
        "a pre-pair failure cannot authorize TURN fallback"
    );
}

#[tokio::test]
async fn unpaired_client_cannot_announce_direct_connectivity() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let (mut first, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    let response = report(&mut first, true).await;
    let stored = {
        let state = stats.state.lock().await;
        state.rooms.values().next().unwrap().peers[0]
            .as_ref()
            .unwrap()
            .direct_result
    };
    finish(stop, task).await;
    assert_eq!(response["code"], WsResponseCode::NO_PERMISSION as i32);
    assert_eq!(stored, None);
}

#[tokio::test]
async fn mixed_network_reports_preserve_direct_state_in_both_orders() {
    for reports in [[true, false], [false, true]] {
        let (stop, _stats, address, task) = start(P2pRuntimeOptions::default()).await;
        let url = format!("ws://{address}");
        let (mut first, _) = connect_async(&url).await.unwrap();
        let (mut second, _) = connect_async(&url).await.unwrap();
        join(&mut first, "first").await;
        joined(&mut first).await;
        join(&mut second, "second").await;
        joined(&mut second).await;
        // 配对事件在两次结果之前，先消费它们以准确判断最终广播。
        for client in [&mut first, &mut second] {
            receive(client, |value| {
                value["code"] == P2pWsCode::START_STATE as i32
                    && value["data"]["state"] == P2pStartState::WAITING_NETWORK as i32
            })
            .await;
        }
        assert_eq!(
            report(&mut first, reports[0]).await["code"],
            WsResponseCode::OK as i32
        );
        for client in [&mut first, &mut second] {
            receive(client, |value| {
                value["code"] == P2pWsCode::START_STATE as i32
            })
            .await;
        }
        assert_eq!(
            report(&mut second, reports[1]).await["code"],
            WsResponseCode::OK as i32
        );
        let mut final_states = Vec::new();
        for client in [&mut first, &mut second] {
            let state = receive(client, |value| {
                value["code"] == P2pWsCode::START_STATE as i32
            })
            .await;
            final_states.push(state["data"]["state"].as_i64().unwrap());
        }
        // 成功一端随后也报告失败时，双方当前结果均失败，应正常回退至 TURN。
        let successful = if reports[0] { &mut first } else { &mut second };
        assert_eq!(
            report(successful, false).await["code"],
            WsResponseCode::OK as i32
        );
        for client in [&mut first, &mut second] {
            let waiting = receive(client, |value| {
                value["code"] == P2pWsCode::START_STATE as i32
            })
            .await;
            assert_eq!(waiting["data"]["state"], P2pStartState::WAITING_TURN as i32);
            let ice = receive(client, |value| {
                value["code"] == P2pWsCode::ICE_CONFIG as i32
            })
            .await;
            assert_eq!(ice["data"]["turn_enabled"], true);
        }
        finish(stop, task).await;
        assert_eq!(
            final_states,
            vec![P2pStartState::DIRECT as i64; 2],
            "{reports:?}"
        );
    }
}

#[tokio::test]
async fn replacement_peer_does_not_inherit_previous_direct_result() {
    let (stop, _stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    join(&mut second, "second").await;
    joined(&mut second).await;
    assert_eq!(
        report(&mut first, true).await["code"],
        WsResponseCode::OK as i32
    );
    second.close(None).await.unwrap();
    receive(&mut first, |value| {
        value["code"] == P2pWsCode::PEER_LEFT as i32
    })
    .await;

    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "replacement").await;
    joined(&mut replacement).await;
    receive(&mut first, |value| {
        value["code"] == P2pWsCode::START_STATE as i32
            && value["data"]["state"] == P2pStartState::WAITING_NETWORK as i32
    })
    .await;
    receive(&mut replacement, |value| {
        value["code"] == P2pWsCode::START_STATE as i32
    })
    .await;
    assert_eq!(
        report(&mut replacement, false).await["code"],
        WsResponseCode::OK as i32
    );
    for client in [&mut first, &mut replacement] {
        let state = receive(client, |value| {
            value["code"] == P2pWsCode::START_STATE as i32
        })
        .await;
        assert_eq!(
            state["data"]["state"],
            P2pStartState::WAITING_NETWORK as i32
        );
    }
    assert_eq!(
        report(&mut first, false).await["code"],
        WsResponseCode::OK as i32
    );
    for client in [&mut first, &mut replacement] {
        let state = receive(client, |value| {
            value["code"] == P2pWsCode::START_STATE as i32
        })
        .await;
        assert_eq!(state["data"]["state"], P2pStartState::WAITING_TURN as i32);
    }
    finish(stop, task).await;
}
