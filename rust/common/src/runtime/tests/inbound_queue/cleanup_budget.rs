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
use tokio::sync::{Notify, Semaphore};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::{
    ClientRequest, Dispatch, GameHandler, GameRegistry, GameSettings, RoomService, RuntimeConfig,
    SessionId, SettingsBuilderResult, SharedGameState,
    run_multi_game_runtime_until_stopped_with_ready, runtime_stop_channel,
};

struct Handler {
    prepared: Arc<Notify>,
    handled: Arc<AtomicUsize>,
    game: GameId,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        self.game
    }

    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 3), HashMap::new())
    }

    fn normalize_common_request(&self, request: &mut ClientRequest) {
        if request.route == 5901 {
            self.prepared.notify_one();
        }
    }

    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        self.handled.fetch_add(1, Ordering::SeqCst);
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

#[derive(Clone, Copy, Debug)]
enum Disconnect {
    Close,
    Abrupt,
    OutboundOverflow,
    InboundOverflow,
    RequestDeadline,
    Stop,
}

#[tokio::test]
async fn peer_close_returns_queued_bytes_before_room_cleanup_can_lock() {
    check_disconnect_releases_queue(Disconnect::Close).await;
}

#[tokio::test]
async fn abrupt_close_returns_queued_bytes_before_room_cleanup_can_lock() {
    check_disconnect_releases_queue(Disconnect::Abrupt).await;
}

#[tokio::test]
async fn outbound_overflow_returns_queued_bytes_before_room_cleanup_can_lock() {
    check_disconnect_releases_queue(Disconnect::OutboundOverflow).await;
}

#[tokio::test]
async fn inbound_overflow_returns_queued_bytes_before_room_cleanup_can_lock() {
    check_disconnect_releases_queue(Disconnect::InboundOverflow).await;
}

#[tokio::test]
async fn request_deadline_returns_queued_bytes_while_room_is_locked() {
    check_disconnect_releases_queue(Disconnect::RequestDeadline).await;
}

#[tokio::test]
async fn shutdown_returns_queued_bytes_before_room_cleanup_can_lock() {
    check_disconnect_releases_queue(Disconnect::Stop).await;
}

async fn check_disconnect_releases_queue(end: Disconnect) {
    const LIMIT: usize = 4096;
    let prepared = Arc::new(Notify::new());
    let budget = Arc::new(Semaphore::new(LIMIT));
    let handled = Arc::new(AtomicUsize::new(0));
    let mut registry = GameRegistry::new();
    registry.inbound_budget = budget.clone();
    registry
        .register(Handler {
            prepared: prepared.clone(),
            handled: handled.clone(),
            game: GameId::LANDLORD,
        })
        .unwrap();
    registry
        .register(Handler {
            prepared: Arc::new(Notify::new()),
            handled: Arc::new(AtomicUsize::new(0)),
            game: GameId::SHENYANG_MAHJONG,
        })
        .unwrap();
    let room = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "cleanup-inbound-budget",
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
    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .unwrap();
    client
        .send(Message::Text(
            json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "owner", "password": "held", "game_id": GameId::LANDLORD as i32},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["route"] == Routes::JOIN as i32 {
                    assert_eq!(value["code"], WsResponseCode::JOINED as i32);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    let locked = room.lock().await;
    let common = locked.room_common_state("held").unwrap();
    let outbound = stats.senders.lock().await.values().next().unwrap().clone();
    let request = json!({"route": 5901, "data": {}}).to_string();
    let queued_bytes = LIMIT - request.len();
    client.send(Message::Text(request.into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), prepared.notified())
        .await
        .unwrap();
    client
        .send(Message::Text("x".repeat(queued_bytes).into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while budget.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("active and queued frames fill the shared budget");
    assert_eq!(handled.load(Ordering::SeqCst), 0);
    match end {
        Disconnect::Close => client.close(None).await.unwrap(),
        Disconnect::Abrupt => drop(client),
        Disconnect::OutboundOverflow => {
            assert_eq!(
                outbound.send(Message::Binary(vec![0; 4 * 1024 * 1024 + 1].into())),
                Err(crate::runtime::SessionSendError::Full)
            );
        }
        Disconnect::InboundOverflow => client.send(Message::Text("y".into())).await.unwrap(),
        Disconnect::RequestDeadline => {
            // 对端仍在线，未触及 60 秒空闲超时。
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
            tokio::time::resume();
        }
        Disconnect::Stop => stop.stop(),
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("transport must be removed while room cleanup waits");
    // 必须在解锁前归还内存；不能依赖断开成员登记完成才排空应用队列。
    let released = tokio::time::timeout(Duration::from_millis(500), async {
        while budget.available_permits() != LIMIT {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    assert!(!server.is_finished());
    assert!(!common.lock().unwrap().is_disconnected(0));
    assert_eq!(handled.load(Ordering::SeqCst), 0);
    if released {
        // 全部额度必须可复用，而非只把统计数字恢复；锁仍由测试持有。
        let reusable = budget.clone().try_acquire_many_owned(LIMIT as u32).unwrap();
        drop(reusable);
        if !matches!(end, Disconnect::Stop) {
            let (mut healthy, _) = connect_async(format!("ws://{}", stats.listen_addr()))
                .await
                .unwrap();
            healthy.send(Message::Text(json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "healthy", "password": "healthy", "game_id": GameId::SHENYANG_MAHJONG as i32},
            }).to_string().into())).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Message::Text(text) = healthy.next().await.unwrap().unwrap() {
                        let value: Value = serde_json::from_str(&text).unwrap();
                        if value["route"] == Routes::JOIN as i32 {
                            assert_eq!(value["code"], WsResponseCode::JOINED as i32);
                            break;
                        }
                    }
                }
            })
            .await
            .expect("another game must accept requests before blocked room cleanup can finish");
            healthy.close(None).await.unwrap();
        }
    }
    drop(locked);
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(budget.available_permits(), LIMIT);
    assert_eq!(handled.load(Ordering::SeqCst), 0);
    assert!(
        released,
        "disconnected inbound queue must not retain shared memory while waiting for the room lock"
    );
}
