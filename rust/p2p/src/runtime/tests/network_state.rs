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
