use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use p2p::{config::IceServiceConfig, runtime::run_p2p_listener_until_stopped_with_options};
use serde_json::{Value, json};
use share_type_public::{P2pRoutes, WsResponseCode};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn response(client: &mut Client, route: i32) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client.next().await.expect("room request response").unwrap() {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["route"] == route {
                        return value;
                    }
                }
                Message::Ping(payload) => client.send(Message::Pong(payload)).await.unwrap(),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    })
    .await
    .expect("room response arrives")
}

#[tokio::test]
async fn sequential_room_churn_releases_empty_room_state_before_each_new_room() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "room-lifecycle-test-secret".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_p2p_listener_until_stopped_with_options(
        listener,
        ice,
        Duration::from_secs(60),
        Duration::from_secs(20),
        signal,
        Some(ready),
        p2p::runtime::P2pRuntimeOptions {
            max_connections: 1,
            ..Default::default()
        },
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(3)).unwrap()
    })
    .await
    .unwrap();
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();

    for index in 0..128 {
        let room = format!("churn-room-{index}");
        let join = json!({
            "route":P2pRoutes::JOIN as i32,
            "data":{"game":"quoridor","room":room,"name":"single-peer"},
        });
        client
            .send(Message::Text(join.to_string().into()))
            .await
            .unwrap();
        let joined = response(&mut client, P2pRoutes::JOIN as i32).await;
        assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
        assert_eq!(stats.client_count(), 1);
        assert_eq!(stats.room_count().await, 1);

        client
            .send(Message::Text(
                json!({
                    "route":P2pRoutes::LEAVE as i32, "data":{},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let left = response(&mut client, P2pRoutes::LEAVE as i32).await;
        assert_eq!(left["code"], WsResponseCode::OK as i32);
        assert_eq!(stats.client_count(), 1);
        assert_eq!(
            stats.room_count().await,
            0,
            "empty room must be removed after LEAVE iteration {index}"
        );
        // 每轮两条应用消息，主动控制在每秒 30 条以下；不能依赖网络延迟
        // 帮测试限速，也不能因超过限速而把主动断连接误判为房间泄漏。
        tokio::time::sleep(Duration::from_millis(75)).await;
    }

    // 最后一次退房后也不再有成员资格，不能保留已删除房间的信令能力。
    client
        .send(Message::Text(
            json!({
                "route":P2pRoutes::SIGNAL as i32,
                "data":{"target_position":1,"kind":0,"sdp":"v=0\r\n"},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let rejected = response(&mut client, P2pRoutes::SIGNAL as i32).await;
    assert_eq!(rejected["code"], WsResponseCode::NOT_LOGIN as i32);

    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
}
