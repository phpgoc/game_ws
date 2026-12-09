use std::{collections::HashMap, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::{GameId, Routes, WsCode, WsResponseCode};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use ws_common::{
    ClientRequest, Dispatch, GameHandler, GameRegistry, GameSettings, RoomService, RuntimeConfig,
    SessionId, SharedGameState, run_multi_game_runtime_until_stopped_with_ready,
    runtime_stop_channel,
};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Handler;

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE)
    }
}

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
async fn request_ids_survive_routing_and_payload_consumption_without_marking_events() {
    let mut registry = GameRegistry::new();
    registry.register(Handler).unwrap();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "request-id-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(10),
            heartbeat_interval: Duration::from_secs(1),
        },
        registry,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(3)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();

    request(
        &mut first,
        16000,
        json!({"request_id":"before-join"}),
        WsResponseCode::NOT_LOGIN,
        Some("before-join"),
    )
    .await;
    request(
        &mut first,
        Routes::JOIN as i32,
        json!({
            "request_id":"wrong-game", "game_id":GameId::SHENYANG_MAHJONG,
            "name":"first", "password":"request-ids",
        }),
        WsResponseCode::WRONG_GAME,
        Some("wrong-game"),
    )
    .await;
    request(
        &mut first,
        Routes::JOIN as i32,
        json!({
            "request_id":"malformed-join", "game_id":GameId::LANDLORD, "password":"request-ids",
        }),
        WsResponseCode::ERROR_FORMAT,
        Some("malformed-join"),
    )
    .await;

    for (client, name) in [(&mut first, "first"), (&mut second, "second")] {
        let id = format!("join-{name}");
        request(client, Routes::JOIN as i32, json!({
            "request_id":&id, "game_id":GameId::LANDLORD,
            "name":name, "password":"request-ids", "ignored_extension":{"padding":"x".repeat(8*1024)},
        }), WsResponseCode::JOINED, Some(&id)).await;
    }
    receive(&mut first, |value| {
        value.get("route").is_none() && value["code"] == WsCode::JOIN as i32
    })
    .await;

    request(
        &mut first,
        Routes::MESSAGE as i32,
        json!({"request_id":"chat-1", "message":"hello"}),
        WsResponseCode::OK,
        Some("chat-1"),
    )
    .await;
    let event = receive(&mut second, |value| {
        value.get("route").is_none() && value["code"] == WsCode::MESSAGE as i32
    })
    .await;
    assert_eq!(event["data"]["message"], "hello");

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
        Routes::MESSAGE as i32,
        json!({"request_id":"bad-chat", "message":42}),
        WsResponseCode::ERROR_FORMAT,
        Some("bad-chat"),
    )
    .await;

    stop.stop();
    let stats = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}
