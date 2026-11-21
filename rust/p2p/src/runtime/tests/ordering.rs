use super::*;

async fn event(client: &mut Client, code: P2pWsCode) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert!(value.get("route").is_none(), "expected an event");
                assert_eq!(value["code"], code as i32);
                return value;
            }
        }
    })
    .await
    .expect("ordered event arrives")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_replacements_keep_pairing_and_leave_events_in_order() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let url = format!("ws://{address}");
    let (mut waiting, _) = connect_async(&url).await.unwrap();
    join(&mut waiting, "waiting").await;
    joined(&mut waiting).await;
    event(&mut waiting, P2pWsCode::ICE_CONFIG).await;
    event(&mut waiting, P2pWsCode::START_STATE).await;
    for index in 0..12 {
        let name = format!("replacement-{index}");
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, &name).await;
        joined(&mut replacement).await;
        for client in [&mut waiting, &mut replacement] {
            let ice = event(client, P2pWsCode::ICE_CONFIG).await;
            assert_eq!(ice["data"]["turn_enabled"], false);
            let peer = event(client, P2pWsCode::PEER_STATE).await;
            assert!(peer["data"]["peer_name"] == name || peer["data"]["peer_name"] == "waiting");
            let start = event(client, P2pWsCode::START_STATE).await;
            assert_eq!(
                start["data"]["state"],
                P2pStartState::WAITING_NETWORK as i32
            );
        }
        replacement.close(None).await.unwrap();
        let left = event(&mut waiting, P2pWsCode::PEER_LEFT).await;
        assert_eq!(left["data"]["peer_position"], 1);
    }
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
}
