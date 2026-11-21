use super::*;

#[tokio::test]
async fn a_control_frame_flood_disconnects_only_its_sender_and_releases_the_seat() {
    let runtime = Runtime::start().await;
    let mut flooding = runtime.connect("flooding").await;
    let mut peer = runtime.connect("peer").await;
    // Pong 不产生应用响应或进入待处理队列，因此不能依赖队列满来保护读取循环。
    for _ in 0..256 {
        if flooding
            .send(Message::Pong(Vec::new().into()))
            .await
            .is_err()
        {
            break;
        }
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(2), async {
        while runtime.stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if disconnected.is_ok() {
        let left = receive(&mut peer, |value| {
            value["code"] == P2pWsCode::PEER_LEFT as i32
        })
        .await;
        assert_eq!(left["data"]["peer_position"], 0);
        let mut replacement = runtime.connect("replacement").await;
        send(
            &mut replacement,
            serde_json::json!({"route": 5902, "data": {}}),
        )
        .await;
        let response = receive(&mut replacement, |value| value["route"] == 5902).await;
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
        send(&mut peer, serde_json::json!({"route": 5903, "data": {}})).await;
        let response = receive(&mut peer, |value| value["route"] == 5903).await;
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    }
    runtime.finish().await;
    disconnected.expect("control-frame floods must close without waiting for idle timeout");
}

#[tokio::test]
async fn normal_mixed_control_and_application_messages_remain_usable() {
    let runtime = Runtime::start().await;
    let mut client = runtime.connect("normal").await;
    // 短时间少量心跳与信令共存，服务应保持原有请求 ID 和响应语义。
    for index in 0..10 {
        client.send(Message::Pong(Vec::new().into())).await.unwrap();
        client.send(Message::Ping(Vec::new().into())).await.unwrap();
        client
            .send(Message::Binary(vec![1, 2, 3].into()))
            .await
            .unwrap();
        send(
            &mut client,
            serde_json::json!({
                "route": 5902, "data": {"request_id": format!("normal-{index}")}
            }),
        )
        .await;
        let response = receive(&mut client, |value| value["route"] == 5902).await;
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
        assert_eq!(response["request_id"], format!("normal-{index}"));
    }
    assert_eq!(runtime.stats.client_count(), 1);
    runtime.finish().await;
}
