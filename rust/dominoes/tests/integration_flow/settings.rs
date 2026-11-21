use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_setting_batches_keep_websocket_clients_and_later_joins_consistent() {
    let (server, url, stop) =
        start_server("dominoes-atomic-settings", DominoesGameHandler::default()).await;
    let room = "dominoes-atomic-settings";
    let mut owner = connect_client(&url).await;
    let mut guest = connect_client(&url).await;
    let baseline = join(&mut owner, "owner", room).await;
    join(&mut guest, "guest", room).await;
    for patch in [
        json!({"rule": 1, "target_score": 1, "unknown": 1}),
        json!({"rule": 1, "target_score": 1, "settlement_time": 0}),
        json!({"rule": 1, "target_score": 1, "settlement_time": 31}),
        json!({"rule": -1, "target_score": 1, "settlement_time": 12}),
        json!({"rule": 2, "target_score": 1, "settlement_time": 12}),
    ] {
        send_request(
            &mut owner,
            Routes::SETTING as i32,
            json!({"current_configs": patch}),
        )
        .await;
        let rejected = recv_until(&mut owner, "rejected setting batch", |value| {
            value["route"] == json!(Routes::SETTING as i32)
        })
        .await;
        assert_eq!(rejected["code"], json!(WsResponseCode::ERROR_FORMAT as i32));

        // JOIN is a response barrier on the guest connection. Check every frame
        // through that response instead of relying on a no-event sleep timeout.
        send_request(
            &mut guest,
            Routes::JOIN as i32,
            json!({
                "name": "guest", "password": room,
                "game_id": GameId::DOMINOES as i32,
                "session_id": "test-session-guest",
            }),
        )
        .await;
        let current = recv_until(&mut guest, "guest configuration after rejection", |value| {
            assert!(
                value.get("route").is_some() || value["code"] != json!(WsCode::SETTING as i32),
                "rejected batches must not broadcast settings: {value}",
            );
            value["route"] == json!(Routes::JOIN as i32)
        })
        .await;
        assert_eq!(current["code"], json!(WsResponseCode::JOINED as i32));
        for key in ["current_configs", "param_descriptions"] {
            assert_eq!(current["data"][key], baseline["data"][key]);
        }
    }

    let mut later = connect_client(&url).await;
    let joined = join(&mut later, "later", room).await;
    for key in ["current_configs", "param_descriptions"] {
        assert_eq!(joined["data"][key], baseline["data"][key]);
    }

    let mut expected = baseline["data"]["current_configs"].clone();
    expected["rule"] = json!(1);
    expected["settlement_time"] = json!(12);
    send_request(
        &mut owner,
        Routes::SETTING as i32,
        json!({"current_configs": {"rule": 1, "settlement_time": 12}}),
    )
    .await;
    let accepted = recv_until(&mut owner, "accepted setting batch", |value| {
        value["route"] == json!(Routes::SETTING as i32)
    })
    .await;
    assert_eq!(accepted["code"], json!(WsResponseCode::OK as i32));
    assert_eq!(accepted["data"]["current_configs"], expected);
    for client in [&mut guest, &mut later] {
        let event = recv_until(client, "complete setting broadcast", |value| {
            value.get("route").is_none() && value["code"] == json!(WsCode::SETTING as i32)
        })
        .await;
        assert_eq!(event["data"]["current_configs"], expected);
    }
    let mut final_guest = connect_client(&url).await;
    let joined = join(&mut final_guest, "final-guest", room).await;
    assert_eq!(joined["data"]["current_configs"], expected);
    assert_eq!(
        joined["data"]["param_descriptions"]["rule"]["Enum"]["default"],
        1
    );
    assert_eq!(
        joined["data"]["param_descriptions"]["settlement_time"]["Range"]["default"],
        12,
    );

    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("runtime stops")
        .expect("runtime task joins")
        .expect("runtime exits successfully");
}
