use super::super::duplicate_request_tests::facts;
use super::*;

async fn barrier(client: &mut Client) {
    send(client, 999_999, json!({"request_id": "expiry-barrier"})).await;
    let response = next(client).await;
    assert_eq!(
        response["route"], 999_999,
        "unexpected game event: {response}"
    );
    assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    assert_eq!(response["request_id"], "expiry-barrier");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_operations_are_rejected_without_broadcast_over_real_websockets() {
    let inner = LandlordGameHandler::default();
    let states = inner.loop_states.clone();
    let (context, received) = oneshot::channel();
    let (ready, ready_result) = std::sync::mpsc::sync_channel(1);
    let (stop, signal) = ws_common::runtime_stop_channel();
    let server = tokio::spawn(ws_common::run_room_runtime_until_stopped_with_ready(
        ws_common::RuntimeConfig {
            service_name: "landlord-expired-operation-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(30),
        },
        ControlledHandler {
            inner,
            context: Some(context),
        },
        signal,
        ready,
    ));
    let address = ready_result
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .listen_addr();
    let (_, room) = received.await.unwrap();
    let key = "expired-operation-ws";
    let mut clients = Vec::new();
    for position in 0..3 {
        let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
        send(
            &mut client,
            Routes::JOIN as i32,
            json!({
                "name": format!("P{position}"), "password": key, "game_id": GameId::LANDLORD as i32
            }),
        )
        .await;
        let response = until(&mut client, |value| value["route"] == Routes::JOIN as i32).await;
        assert_eq!(response["code"], WsResponseCode::JOINED as i32);
        clients.push(client);
    }
    // 清空其他玩家 JOIN 的通知，再以同连接响应界定后续事件边界。
    for client in &mut clients {
        send(client, 999_999, json!({"request_id": "joined"})).await;
        until(client, |value| value["request_id"] == "joined").await;
    }
    for (index, (phase, mut data)) in [
        (LandlordPhase::CallLandlord, json!({"score": 0})),
        (LandlordPhase::CallLandlord, json!({"score": 3})),
        (LandlordPhase::Play, json!({"cards": [3]})),
        (LandlordPhase::Play, json!({"cards": []})),
    ]
    .into_iter()
    .enumerate()
    {
        // 延后后台消费，以确定性覆盖倒计时归零至自动动作提交之间的窗口。
        let state = {
            let mut service = room.lock().await;
            service.reset_room_common_state_for_new_game(key).unwrap();
            let state = build_state(&mut service, key, phase);
            state.lock().unwrap().set_turn_countdown(0);
            states.lock().unwrap().insert(key.into(), state.clone());
            state
        };
        let (route, event_code) = if phase == LandlordPhase::Play {
            (Routes::PLAY as i32, WsCode::PLAY)
        } else {
            (LandlordRoutes::CALL_LANDLORD as i32, WsCode::CALL_LANDLORD)
        };
        let request_id = format!("expired-{index}");
        data["request_id"] = json!(request_id);
        let before = facts(&state);
        send(&mut clients[0], route, data.clone()).await;
        let rejected = next(&mut clients[0]).await;
        assert_eq!(rejected["route"], route);
        assert_eq!(rejected["code"], WsResponseCode::NO_PERMISSION as i32);
        assert_eq!(rejected["request_id"], request_id);
        assert!(rejected.get("data").is_none_or(Value::is_null));
        assert_eq!(facts(&state), before);
        for client in &mut clients {
            barrier(client).await;
        }

        // 同一个合法动作在尚余一秒的窗口仍可接受，且每人只收到一次广播。
        state.lock().unwrap().set_turn_countdown(1);
        data["request_id"] = json!(format!("open-{index}"));
        send(&mut clients[0], route, data.clone()).await;
        for client in &mut clients {
            let event = next(client).await;
            assert!(event.get("route").is_none());
            assert_eq!(event["code"], event_code as i32);
            let field = if phase == LandlordPhase::Play {
                "cards"
            } else {
                "score"
            };
            assert_eq!(event["data"][field], data[field]);
        }
        let accepted = next(&mut clients[0]).await;
        assert_eq!(accepted["route"], route);
        assert_eq!(accepted["code"], WsResponseCode::OK as i32);
        assert_eq!(accepted["request_id"], data["request_id"]);
        assert!(state.lock().unwrap().action_received());
        for client in &mut clients {
            barrier(client).await;
        }
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
