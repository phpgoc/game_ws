#![cfg(not(feature = "official"))]

use std::{sync::mpsc::sync_channel, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::{GameId, Routes, WsResponseCode};
use tokio::{net::TcpStream, task::JoinHandle, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use ws_common::{
    GameRegistry, RuntimeConfig, RuntimeStats, RuntimeStopHandle,
    run_multi_game_runtime_until_stopped_with_ready, runtime_stop_channel,
};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

const OFFICIAL_GAMES: [GameId; 7] = [
    GameId::LANDLORD,
    GameId::SHENYANG_MAHJONG,
    GameId::TRACTOR,
    GameId::UPGRADE,
    GameId::DOMINOES,
    GameId::WHO_IS_LANDLORD,
    GameId::NIANGNIANG,
];
const POKER_GAMES: [GameId; 7] = [
    GameId::TEXAS_HOLD_EM,
    GameId::OPEN_HOLD_EM,
    GameId::BOTH_HOLD_EM,
    GameId::OPEN_ALL_HOLD_EM,
    GameId::FOUR_HOLD_EM,
    GameId::FOUR_ALL_HOLD_EM,
    GameId::OMAHA_HOLD_EM,
];

struct Server {
    stop: RuntimeStopHandle,
    task: JoinHandle<anyhow::Result<RuntimeStats>>,
    stats: RuntimeStats,
}

impl Server {
    async fn start(registry: GameRegistry) -> Self {
        let (stop, signal) = runtime_stop_channel();
        let (ready_tx, ready_rx) = sync_channel(1);
        let task = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
            RuntimeConfig {
                service_name: "server-routing-test",
                listen_addr: "127.0.0.1:0".to_owned(),
                idle_timeout: Duration::from_secs(30),
                heartbeat_interval: Duration::from_secs(10),
            },
            registry,
            signal,
            ready_tx,
        ));
        let stats = tokio::task::spawn_blocking(move || {
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        })
        .await
        .unwrap();
        Self { stop, task, stats }
    }

    async fn connect(&self) -> Client {
        connect_async(format!("ws://{}", self.stats.listen_addr()))
            .await
            .unwrap()
            .0
    }

    async fn shutdown(self) {
        self.stop.stop();
        let stats = timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stats.client_count().await, 0);
    }
}

async fn request(client: &mut Client, route: Routes, mut data: Value) -> Value {
    data["request_id"] = json!("routing-test");
    client
        .send(Message::Text(
            json!({"route": route as i32, "data": data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            match client.next().await.unwrap().unwrap() {
                Message::Text(text) => {
                    let response: Value = serde_json::from_str(&text).unwrap();
                    if response["route"] == route as i32 && response["request_id"] == "routing-test"
                    {
                        return response;
                    }
                }
                Message::Ping(payload) => client.send(Message::Pong(payload)).await.unwrap(),
                Message::Close(_) => panic!("server closed before responding"),
                _ => {}
            }
        }
    })
    .await
    .expect("request must receive a response")
}

async fn join(client: &mut Client, game: GameId, room: &str) -> Value {
    request(
        client,
        Routes::JOIN,
        json!({"game_id": game, "name": "player", "password": room}),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_official_games_share_a_port_with_separate_rooms_and_no_ai() {
    let server = Server::start(ws_official_server::game_registry().unwrap()).await;
    let mut clients = Vec::new();
    for game in OFFICIAL_GAMES {
        let mut client = server.connect().await;
        let response = join(&mut client, game, "same-room").await;
        assert_eq!(
            response["data"]["supports_ai_players"], false,
            "{game:?}: {response}"
        );
        assert_eq!(
            response["code"],
            WsResponseCode::JOINED as i32,
            "{game:?}: {response}"
        );
        let response = request(&mut client, Routes::ADD_AI, json!({"count": 1})).await;
        assert_eq!(
            response["code"],
            WsResponseCode::NO_PERMISSION as i32,
            "{game:?}: {response}"
        );
        clients.push(client);
    }
    assert_eq!(server.stats.room_count().await, 7);

    // 已绑定连接不能通过另一个游戏的 JOIN 切换处理器。
    let response = join(&mut clients[0], GameId::TRACTOR, "another-room").await;
    assert_eq!(response["code"], WsResponseCode::WRONG_GAME as i32);
    assert_eq!(server.stats.room_count().await, 7);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_entry_rejects_poker_and_p2p_then_accepts_a_valid_retry() {
    let server = Server::start(ws_official_server::game_registry().unwrap()).await;
    let mut client = server.connect().await;
    for game in POKER_GAMES.into_iter().chain([GameId::P2P, GameId::ALL]) {
        let response = join(&mut client, game, "wrong-entry").await;
        assert_eq!(
            response["code"],
            WsResponseCode::WRONG_GAME as i32,
            "{game:?}: {response}"
        );
        assert_eq!(server.stats.room_count().await, 0);
    }
    let response = join(&mut client, GameId::LANDLORD, "retry").await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unofficial_entry_only_accepts_all_four_poker_variants() {
    let server = Server::start(ws_server::game_registry().unwrap()).await;
    let mut client = server.connect().await;
    for game in OFFICIAL_GAMES.into_iter().chain([GameId::P2P, GameId::ALL]) {
        let response = join(&mut client, game, "wrong-entry").await;
        assert_eq!(
            response["code"],
            WsResponseCode::WRONG_GAME as i32,
            "{game:?}: {response}"
        );
        assert_eq!(server.stats.room_count().await, 0);
    }
    let mut clients = Vec::new();
    for game in POKER_GAMES {
        let mut client = server.connect().await;
        let response = join(&mut client, game, &format!("poker-{}", game as i32)).await;
        assert_eq!(
            response["code"],
            WsResponseCode::JOINED as i32,
            "{game:?}: {response}"
        );
        clients.push(client);
    }
    assert_eq!(server.stats.room_count().await, 4);
    server.shutdown().await;
}
