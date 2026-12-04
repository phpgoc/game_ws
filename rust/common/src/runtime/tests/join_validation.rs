use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::{GameId, Routes, WsResponseCode};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::*;

struct Handler {
    game: GameId,
    authorizations: Arc<AtomicUsize>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        self.game
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(crate::SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (crate::GameSettings::new(1, 6), HashMap::new())
    }
    fn authorize_join(&self, _: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        self.authorizations.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { JoinAuthorization::ALLOW_NONMEMBER })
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

#[tokio::test]
async fn all_seven_games_reject_invalid_join_fields_before_authorization_and_accept_byte_limits() {
    let mut registry = GameRegistry::new();
    let games = [
        GameId::LANDLORD,
        GameId::SHENYANG_MAHJONG,
        GameId::TRACTOR,
        GameId::UPGRADE,
        GameId::DOMINOES,
        GameId::WHO_IS_LANDLORD,
        GameId::NIANGNIANG,
    ];
    let counters: Vec<_> = games
        .iter()
        .map(|_| Arc::new(AtomicUsize::new(0)))
        .collect();
    for (game, authorizations) in games.into_iter().zip(&counters) {
        registry
            .register(Handler {
                game,
                authorizations: authorizations.clone(),
            })
            .unwrap();
    }
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "join-validation-order",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        registry,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    for (game_index, (game, counter)) in games.into_iter().zip(&counters).enumerate() {
        let (mut client, _) = connect_async(&url).await.unwrap();
        let baseline = json!({"name": "player", "password": "room", "game_id": game as i32});
        for (index, (field, value)) in [
            ("name", json!("")),
            ("password", json!("")),
            ("name", json!("n".repeat(65))),
            ("password", json!("r".repeat(129))),
            ("avatar_url", json!("a".repeat(1025))),
            ("session_id", json!("s".repeat(513))),
            ("name", json!("名".repeat(22))),
            ("password", json!("房".repeat(43))),
            ("avatar_url", json!("图".repeat(342))),
            ("session_id", json!("号".repeat(171))),
            ("name", json!(12)),
            ("session_id", Value::Null),
        ]
        .into_iter()
        .enumerate()
        {
            let mut payload = baseline.clone();
            payload[field] = value;
            let request_id = format!("invalid-{index}");
            payload["request_id"] = json!(request_id);
            let response = join(&mut client, payload).await;
            assert_eq!(
                response["code"],
                WsResponseCode::ERROR_FORMAT as i32,
                "{game:?}, {field}"
            );
            assert_eq!(response["request_id"], request_id);
            assert_eq!(
                counter.load(Ordering::SeqCst),
                0,
                "{game:?}, {field} must not invoke authorization"
            );
            assert_eq!(stats.room_count().await, game_index);
        }
        let accepted = join(
            &mut client,
            json!({
                "name": format!("{}n", "名".repeat(21)),
                "password": format!("{}rr", "房".repeat(42)), "game_id": game as i32,
                "avatar_url": format!("{}a", "图".repeat(341)),
                "session_id": format!("{}ss", "号".repeat(170)),
            }),
        )
        .await;
        assert_eq!(accepted["code"], WsResponseCode::JOINED as i32, "{game:?}");
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        let response = join(
            &mut client,
            json!({
                "name": "bad".repeat(22), "password": "other", "game_id": game as i32,
            }),
        )
        .await;
        assert_eq!(response["code"], WsResponseCode::ERROR_FORMAT as i32);
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "invalid retry must not reauthorize"
        );
        let repeated = join(
            &mut client,
            json!({
                "name": format!("{}n", "名".repeat(21)),
                "password": format!("{}rr", "房".repeat(42)), "game_id": game as i32,
            }),
        )
        .await;
        assert_eq!(repeated["code"], WsResponseCode::JOINED as i32);
        assert_eq!(
            repeated["data"]["self_position"],
            accepted["data"]["self_position"]
        );
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert_eq!(stats.room_count().await, game_index + 1);
        client.close(None).await.unwrap();
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}

async fn join(
    client: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    payload: Value,
) -> Value {
    client
        .send(Message::Text(
            json!({"route": Routes::JOIN as i32, "data": payload})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(frame) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&frame).unwrap();
                if value["route"] == Routes::JOIN as i32 {
                    return value;
                }
            }
        }
    })
    .await
    .expect("invalid input must receive a response without waiting on authorization")
}
