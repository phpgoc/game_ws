use std::{collections::HashMap, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::{GameId, Routes, WsJoinRequest, WsResponseCode};
use tokio::{
    net::TcpStream,
    sync::{Notify, Semaphore},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

use crate::{
    ClientRequest, Dispatch, GameHandler, GameRegistry, GameSettings, JoinAuthorization,
    JoinAuthorizationFuture, RoomService, RuntimeConfig, SessionId, SettingsBuilderResult,
    SharedGameState, run_multi_game_runtime_until_stopped_with_ready, runtime_stop_channel,
};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Handler {
    entered: Arc<Notify>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 3), HashMap::new())
    }

    fn authorize_join(&self, join: &WsJoinRequest) -> JoinAuthorizationFuture {
        let slow = join.name.starts_with("slow");
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            if slow {
                entered.notify_one();
                std::future::pending::<()>().await;
            }
            JoinAuthorization::ALLOW_NONMEMBER
        })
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

fn join(name: &str) -> String {
    json!({"route": Routes::JOIN as i32, "data": {
        "game_id": GameId::LANDLORD, "name": name, "password": name,
    }})
    .to_string()
}

async fn budget_is(budget: &Semaphore, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while budget.available_permits() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued and active requests must charge the shared runtime budget");
}

#[tokio::test]
async fn unfinished_frames_share_transport_capacity_and_stop_unblocks_all_readers() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };

    let mut registry = GameRegistry::new();
    let transport = registry.inbound_transport.clone();
    let application = registry.inbound_budget.clone();
    assert!(!Arc::ptr_eq(&application, &transport));
    let capacity = transport.available_permits();
    registry
        .register(Handler {
            entered: Arc::new(Notify::new()),
        })
        .unwrap();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "fragment-capacity",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(20),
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
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();
    let reserved = transport
        .clone()
        .try_acquire_many_owned((capacity - 12 * 1024) as u32)
        .unwrap();
    for client in [&mut first, &mut second] {
        client
            .send(Message::Frame(Frame::message(
                vec![b'x'; 8192],
                OpCode::Data(Data::Text),
                false,
            )))
            .await
            .unwrap();
    }
    budget_is(&transport, 0).await;
    assert_eq!(stats.client_count().await, 2);
    assert_eq!(
        application.available_permits(),
        super::super::MAX_TOTAL_BYTES
    );
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
    drop(reserved);
    assert_eq!(transport.available_permits(), capacity);
}

#[tokio::test]
async fn connections_share_inbound_bytes_and_disconnect_returns_their_charge() {
    check_runtime_budget(false).await;
}

#[tokio::test]
async fn shutdown_releases_both_queued_and_in_flight_inbound_bytes() {
    check_runtime_budget(true).await;
}

async fn check_runtime_budget(stop_while_pending: bool) {
    const LIMIT: usize = 4096;
    const PAYLOAD_BYTES: usize = 2048;
    let mut registry = GameRegistry::new();
    let budget = Arc::new(Semaphore::new(LIMIT));
    registry.inbound_budget = Arc::clone(&budget);
    let entered = Arc::new(Notify::new());
    registry
        .register(Handler {
            entered: Arc::clone(&entered),
        })
        .unwrap();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "inbound-shared-budget",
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
    let mut clients: Vec<Client> = Vec::new();
    let mut join_bytes = 0;
    for name in ["slow-first", "slow-second"] {
        let (mut client, _) = connect_async(&url).await.unwrap();
        let request = join(name);
        join_bytes += request.len();
        client.send(Message::Text(request.into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        clients.push(client);
    }
    budget_is(&budget, LIMIT - join_bytes).await;
    clients[0]
        .send(Message::Text("x".repeat(PAYLOAD_BYTES).into()))
        .await
        .unwrap();
    budget_is(&budget, LIMIT - join_bytes - PAYLOAD_BYTES).await;

    if !stop_while_pending {
        // This frame fits the second connection's own queue; only the shared budget is full.
        clients[1]
            .send(Message::Text("y".repeat(PAYLOAD_BYTES).into()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while stats.client_count().await != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the connection exceeding the runtime budget must be disconnected");
        budget_is(&budget, LIMIT - join("slow-first").len() - PAYLOAD_BYTES).await;
        drop(clients);
        budget_is(&budget, LIMIT).await;

        let (mut healthy, _) = connect_async(&url).await.unwrap();
        healthy
            .send(Message::Text(join("healthy").into()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Message::Text(text) = healthy.next().await.unwrap().unwrap() {
                    let response: Value = serde_json::from_str(&text).unwrap();
                    if response["route"] == Routes::JOIN as i32 {
                        assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                        break;
                    }
                }
            }
        })
        .await
        .expect("the runtime must admit a healthy connection after budget recovery");
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(budget.available_permits(), LIMIT);
    assert_eq!(stats.client_count().await, 0);
}
