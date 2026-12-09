use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use p2p::{config::IceServiceConfig, runtime::run_p2p_listener_until_stopped};
use serde_json::{Value, json};
use share_type_public::{P2pRoutes, P2pWsCode, WsResponseCode};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn receive(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client
                .next()
                .await
                .expect("connection remains open")
                .unwrap()
            {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value.get("route").is_none() {
                        assert!(
                            value.get("request_id").is_none(),
                            "events must not carry request IDs"
                        );
                    }
                    if predicate(&value) {
                        return value;
                    }
                }
                Message::Ping(payload) => client.send(Message::Pong(payload)).await.unwrap(),
                other => panic!("unexpected WebSocket frame: {other:?}"),
            }
        }
    })
    .await
    .expect("response arrives")
}

async fn request(
    client: &mut Client,
    route: i32,
    data: Value,
    code: WsResponseCode,
    expected_id: Option<&str>,
) {
    client
        .send(Message::Text(
            json!({"route":route,"data":data}).to_string().into(),
        ))
        .await
        .unwrap();
    let response = receive(client, |value| value["route"] == route).await;
    assert_eq!(response["code"], code as i32);
    assert_eq!(
        response.get("request_id").and_then(Value::as_str),
        expected_id
    );
    if expected_id.is_none() {
        assert!(response.get("request_id").is_none());
    }
}

#[tokio::test]
async fn request_ids_survive_large_payloads_and_errors_without_leaking_to_peers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "request-id-test-secret".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let server = tokio::spawn(run_p2p_listener_until_stopped(
        listener,
        ice,
        Duration::from_secs(10),
        Duration::from_secs(1),
        signal,
        None,
    ));
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();

    request(
        &mut first,
        16000,
        json!({"request_id":"before-join"}),
        WsResponseCode::NOT_IN_RANGE,
        Some("before-join"),
    )
    .await;
    request(
        &mut first,
        P2pRoutes::JOIN as i32,
        json!({
            "request_id":"malformed-join", "game":"quoridor", "room":"request-ids",
        }),
        WsResponseCode::ERROR_FORMAT,
        Some("malformed-join"),
    )
    .await;
    request(
        &mut first,
        P2pRoutes::JOIN as i32,
        json!({
            "request_id":"join-first", "game":"quoridor", "room":"request-ids", "name":"first",
            "ignored_extension":{"padding":"x".repeat(2*1024*1024-1024)},
        }),
        WsResponseCode::JOINED,
        Some("join-first"),
    )
    .await;
    receive(&mut first, |value| {
        value["code"] == P2pWsCode::ICE_CONFIG as i32
    })
    .await;
    request(
        &mut second,
        P2pRoutes::JOIN as i32,
        json!({
            "request_id":"join-second", "game":"quoridor", "room":"request-ids", "name":"second",
        }),
        WsResponseCode::JOINED,
        Some("join-second"),
    )
    .await;
    receive(&mut first, |value| {
        value["code"] == P2pWsCode::PEER_STATE as i32
    })
    .await;

    request(
        &mut first,
        P2pRoutes::SIGNAL as i32,
        json!({
            "request_id":"signal-1", "target_position":1, "kind":0, "sdp":"v=0\r\n",
        }),
        WsResponseCode::OK,
        Some("signal-1"),
    )
    .await;
    let event = receive(&mut second, |value| {
        value["code"] == P2pWsCode::SIGNAL as i32
    })
    .await;
    assert_eq!(event["data"]["sdp"], "v=0\r\n");

    let boundary = "a".repeat(64);
    for (id, expected) in [
        (json!(&boundary), Some(boundary.as_str())),
        (json!("a".repeat(65)), None),
        (json!(""), None),
        (json!("中文"), None),
        (Value::Null, None),
        (json!(42), None),
        (json!({"id":"nested"}), None),
        (json!(["id"]), None),
    ] {
        request(
            &mut first,
            16000,
            json!({"request_id":id, "ignored_extension":"x".repeat(8*1024)}),
            WsResponseCode::NOT_IN_RANGE,
            expected,
        )
        .await;
    }
    request(
        &mut first,
        16000,
        json!({}),
        WsResponseCode::NOT_IN_RANGE,
        None,
    )
    .await;
    request(
        &mut first,
        P2pRoutes::SIGNAL as i32,
        json!({"request_id":"bad-signal", "target_position":"wrong"}),
        WsResponseCode::ERROR_FORMAT,
        Some("bad-signal"),
    )
    .await;
    request(
        &mut first,
        P2pRoutes::LEAVE as i32,
        json!({"request_id":"leave-1"}),
        WsResponseCode::OK,
        Some("leave-1"),
    )
    .await;
    receive(&mut second, |value| {
        value["code"] == P2pWsCode::PEER_LEFT as i32
    })
    .await;

    stop.send(true).unwrap();
    let stats = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
}
