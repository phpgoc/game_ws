use super::super::duplicate_request_tests::facts;
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn away_requests_cannot_replace_controlled_turns_and_back_restores_manual_actions() {
    let inner = LandlordGameHandler::default();
    let states = inner.loop_states.clone();
    let (context, received) = oneshot::channel();
    let (ready, ready_result) = std::sync::mpsc::sync_channel(1);
    let (stop, signal) = ws_common::runtime_stop_channel();
    let server = tokio::spawn(ws_common::run_room_runtime_until_stopped_with_ready(
        ws_common::RuntimeConfig {
            service_name: "landlord-manual-control-test",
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
    let key = "manual-control-ws";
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
    for phase in [LandlordPhase::CallLandlord, LandlordPhase::Play] {
        for member in [false, true] {
            let state = {
                let mut service = room.lock().await;
                service.reset_room_common_state_for_new_game(key).unwrap();
                let state = build_state(&mut service, key, phase);
                let owner = state.lock().unwrap().base.lock().unwrap().players[&0].0;
                assert!(service.set_session_active_membership(owner, member));
                states.lock().unwrap().insert(key.into(), state.clone());
                state
            };
            // 使用真实 AWAY/BACK 路由。延后后台消费，确定性覆盖控制权交接窗口。
            send(&mut clients[0], Routes::AWAY as i32, json!({})).await;
            let away = until(&mut clients[0], |value| {
                value.get("route").is_none() && value["code"] == WsCode::AWAY as i32
            })
            .await;
            assert_eq!(away["data"]["is_ai_takeover"], member);
            let (route, event_code, mut data) = if phase == LandlordPhase::Play {
                (Routes::PLAY as i32, WsCode::PLAY, json!({"cards": [3]}))
            } else {
                (
                    LandlordRoutes::CALL_LANDLORD as i32,
                    WsCode::CALL_LANDLORD,
                    json!({"score": 3}),
                )
            };
            data["request_id"] = json!("blocked-manual");
            let before = facts(&state);
            send(&mut clients[0], route, data.clone()).await;
            let rejected = until(&mut clients[0], |value| value["route"] == route).await;
            assert_eq!(rejected["code"], WsResponseCode::NO_PERMISSION as i32);
            assert_eq!(rejected["request_id"], "blocked-manual");
            assert_eq!(facts(&state), before);
            send(&mut clients[0], Routes::BACK as i32, json!({})).await;
            until(&mut clients[0], |value| {
                value.get("route").is_none() && value["code"] == WsCode::BACK as i32
            })
            .await;
            let base = state.lock().unwrap().base.clone();
            assert!(!base.lock().unwrap().is_away(0));
            assert!(!base.lock().unwrap().is_ai_takeover_position(0));
            data["request_id"] = json!("returned-manual");
            send(&mut clients[0], route, data).await;
            let accepted = until(&mut clients[0], |value| value["route"] == route).await;
            assert_eq!(accepted["code"], WsResponseCode::OK as i32);
            assert_eq!(accepted["request_id"], "returned-manual");
            assert!(state.lock().unwrap().action_received());
            // 观察者按连接内顺序收到 AWAY、BACK，再收到唯一一次合法动作。
            // 即使攻击者能收到拒绝响应，也不能向其他成员广播虚假的成功动作。
            let mut broadcasts = Vec::new();
            let mut saw_back = false;
            loop {
                let value = next(&mut clients[1]).await;
                if value.get("route").is_none() && value["code"] == event_code as i32 {
                    assert!(saw_back, "rejected request leaked a game event before BACK");
                    broadcasts.push(value);
                } else if value.get("route").is_none() && value["code"] == WsCode::BACK as i32 {
                    saw_back = true;
                    assert!(
                        broadcasts.is_empty(),
                        "rejected request leaked a game event"
                    );
                }
                if !broadcasts.is_empty() {
                    break;
                }
            }
            assert_eq!(broadcasts.len(), 1);
        }
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
