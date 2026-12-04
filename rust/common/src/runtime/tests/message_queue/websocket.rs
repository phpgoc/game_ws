use std::{collections::HashMap, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use share_type_public::{GameId, Routes, WsResponseCode};
use tokio::{net::TcpStream, sync::Semaphore};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

use crate::{
    ClientRequest, Dispatch, GameHandler, GameRegistry, GameSettings, RoomService, RuntimeConfig,
    SessionId, SettingsBuilderResult, SharedGameState,
    run_multi_game_runtime_until_stopped_with_ready, runtime_stop_channel,
};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Handler(GameId);

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        self.0
    }

    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 6), HashMap::new())
    }

    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

async fn join(client: &mut Client, game: GameId, room: &str) {
    client
        .send(Message::Text(
            json!({"route": Routes::JOIN as i32, "data": {
                "name": "player", "password": room, "game_id": game,
            }})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(frame) = client.next().await.unwrap().unwrap() {
                let response: serde_json::Value = serde_json::from_str(&frame).unwrap();
                if response["route"] == Routes::JOIN as i32 {
                    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                    return;
                }
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn every_game_uses_one_runtime_outbound_budget_and_shutdown_returns_it() {
    const LIMIT: usize = 4096;
    let budget = Arc::new(Semaphore::new(LIMIT));
    let mut registry = GameRegistry::new();
    registry.outbound_budget = budget.clone();
    let games = [
        GameId::LANDLORD,
        GameId::SHENYANG_MAHJONG,
        GameId::TRACTOR,
        GameId::UPGRADE,
        GameId::DOMINOES,
        GameId::WHO_IS_LANDLORD,
        GameId::NIANGNIANG,
    ];
    for game in games {
        registry.register(Handler(game)).unwrap();
    }
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "outbound-shared-budget",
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
    let mut clients = Vec::new();
    for game in games {
        let (mut client, _) = connect_async(&url).await.unwrap();
        join(&mut client, game, "outbound-room").await;
        clients.push(client);
    }
    let senders = stats.senders.lock().await;
    assert_eq!(senders.len(), games.len());
    let mut sessions = senders.keys().copied().collect::<Vec<_>>();
    sessions.sort_unstable();
    for session in sessions {
        // 保留除一个字节外的全部预算，出站帧仍可容纳于连接自己的 4 MiB 额度。
        let reserved = tokio::time::timeout(
            Duration::from_secs(2),
            budget.clone().acquire_many_owned((LIMIT - 1) as u32),
        )
        .await
        .expect("previous writes must return their shared reservation")
        .unwrap();
        assert_eq!(
            senders[&session].send(Message::Text("xx".into())),
            Err(crate::runtime::SessionSendError::Full)
        );
        assert_eq!(budget.available_permits(), 1);
        drop(reserved);
        assert_eq!(budget.available_permits(), LIMIT);
    }
    drop(senders);
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    join(&mut healthy, GameId::DOMINOES, "recovered-room").await;
    stop.stop();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(budget.available_permits(), LIMIT);
    assert_eq!(stats.client_count().await, 0);
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}
