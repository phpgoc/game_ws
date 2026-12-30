use super::*;
use crate::runtime::{
    GameRegistry, JoinAuthorizationFuture, OfficialStartIdentity, RuntimeStopHandle,
    StartAuthorizationFuture, registry::GameSlot,
};
use futures_util::{SinkExt, StreamExt};
use share_type_public::Routes;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinHandle};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

#[path = "authorization_capacity/session.rs"]
mod session;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Call = (GameId, &'static str);

struct QueryGuard(Arc<AtomicUsize>);

impl Drop for QueryGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Probe {
    normalized: mpsc::Sender<(GameId, i32)>,
    begun: mpsc::Sender<Call>,
    release: Semaphore,
    released_rooms: std::sync::Mutex<Vec<String>>,
    calls: AtomicUsize,
    active: Arc<AtomicUsize>,
    peak: AtomicUsize,
}

impl Probe {
    fn query<T: Send + 'static>(
        self: &Arc<Self>,
        game: GameId,
        operation: &'static str,
        result: T,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let guard = QueryGuard(Arc::clone(&self.active));
        self.begun.try_send((game, operation)).unwrap();
        let probe = Arc::clone(self);
        Box::pin(async move {
            let _guard = guard;
            probe.release.acquire().await.unwrap().forget();
            result
        })
    }
}

struct Handler {
    game: GameId,
    probe: Arc<Probe>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        self.game
    }

    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn normalize_common_request(&self, request: &mut ClientRequest) {
        self.probe
            .normalized
            .try_send((self.game, request.route))
            .unwrap();
    }

    fn authorize_join(&self, join: &WsJoinRequest) -> JoinAuthorizationFuture {
        let authorized = JoinAuthorization {
            user_id: Some(1),
            has_active_membership: true,
            ..JoinAuthorization::ALLOW_NONMEMBER
        };
        if join.name.starts_with("blocked") {
            self.probe.query(self.game, "JOIN", authorized)
        } else {
            Box::pin(async move { authorized })
        }
    }

    fn requires_start_membership_refresh(&self) -> bool {
        true
    }

    fn refresh_start_membership(
        &self,
        identity: OfficialStartIdentity,
    ) -> StartAuthorizationFuture {
        self.probe.query(
            self.game,
            "START",
            JoinAuthorization {
                user_id: Some(identity.user_id),
                has_active_membership: true,
                ..JoinAuthorization::ALLOW_NONMEMBER
            },
        )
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

struct Server {
    stats: RuntimeStats,
    stop: RuntimeStopHandle,
    task: JoinHandle<anyhow::Result<RuntimeStats>>,
    slots: Arc<Semaphore>,
    inbound: Arc<Semaphore>,
    games: Vec<Arc<GameSlot>>,
    probe: Arc<Probe>,
    normalized: mpsc::Receiver<(GameId, i32)>,
    begun: mpsc::Receiver<Call>,
}

impl Server {
    async fn start() -> Self {
        Self::start_with_session_checks(false).await
    }

    async fn start_with_session_checks(check_sessions: bool) -> Self {
        Self::start_with_registry(GameRegistry::new(), check_sessions).await
    }

    async fn start_with_registry(mut registry: GameRegistry, check_sessions: bool) -> Self {
        assert_eq!(registry.authorization_slots.available_permits(), 64);
        let slots = Arc::new(Semaphore::new(1));
        registry.authorization_slots = Arc::clone(&slots);
        let (normalized_tx, normalized) = mpsc::channel(16);
        let (begun_tx, begun) = mpsc::channel(16);
        let probe = Arc::new(Probe {
            normalized: normalized_tx,
            begun: begun_tx,
            release: Semaphore::new(0),
            released_rooms: std::sync::Mutex::default(),
            calls: AtomicUsize::new(0),
            active: Arc::new(AtomicUsize::new(0)),
            peak: AtomicUsize::new(0),
        });
        for game in [GameId::LANDLORD, GameId::DOMINOES] {
            registry
                .register(Handler {
                    game,
                    probe: Arc::clone(&probe),
                })
                .unwrap();
        }
        if check_sessions {
            registry = registry.with_user_room_claim_cache(
                "session-check-test",
                Arc::new(session::Cache(Arc::clone(&probe))),
            );
        }
        let inbound = Arc::clone(&registry.inbound_budget);
        let games = registry.slots.clone();
        let (stop, signal) = runtime_stop_channel();
        let (ready, listening) = std::sync::mpsc::sync_channel(1);
        let task = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
            RuntimeConfig {
                service_name: "authorization-capacity-test",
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
        Self {
            stats,
            stop,
            task,
            slots,
            inbound,
            games,
            probe,
            normalized,
            begun,
        }
    }

    async fn client(&self) -> Client {
        connect_async(format!("ws://{}", self.stats.listen_addr()))
            .await
            .unwrap()
            .0
    }

    async fn normalized(&mut self, game: GameId, route: Routes) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.normalized.recv().await.unwrap() != (game, route as i32) {}
        })
        .await
        .expect("request reaches authorization preparation");
    }

    async fn began(&mut self, expected: Call) {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), self.begun.recv())
                .await
                .expect("authorization constructor starts before deadline")
                .unwrap(),
            expected
        );
    }

    fn assert_one_query_and_unlocked_games(&mut self) {
        assert_eq!(self.probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(self.probe.active.load(Ordering::SeqCst), 1);
        assert!(self.begun.try_recv().is_err());
        for game in &self.games {
            assert!(
                game.handler.try_lock().is_ok(),
                "queued authorization must release handler lock"
            );
            assert!(
                game.room_service.try_lock().is_ok(),
                "queued authorization must release room lock"
            );
        }
    }

    async fn finish(self) {
        self.stop.stop();
        let stats = tokio::time::timeout(Duration::from_secs(2), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stats.client_count().await, 0);
        assert_eq!(self.slots.available_permits(), 1);
        assert_eq!(self.probe.active.load(Ordering::SeqCst), 0);
        assert_eq!(self.probe.peak.load(Ordering::SeqCst), 1);
    }
}

async fn send(client: &mut Client, route: Routes, data: Value) {
    client
        .send(Message::Text(
            serde_json::json!({"route": route as i32, "data": data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
}

async fn join(client: &mut Client, game: GameId, name: &str) {
    send(
        client,
        Routes::JOIN,
        serde_json::json!({
            "game_id": game, "name": name, "password": format!("room-{name}"),
            "session_id": "test-session-token",
        }),
    )
    .await;
}

async fn response(client: &mut Client, route: Routes, code: WsResponseCode) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["route"] == route as i32 {
                    assert_eq!(value["code"], code as i32);
                    return;
                }
            }
        }
    })
    .await
    .expect("authorized request completes");
}

#[tokio::test]
async fn join_and_start_share_authorization_capacity_across_games() {
    let mut server = Server::start().await;
    let mut owner = server.client().await;
    join(&mut owner, GameId::LANDLORD, "owner").await;
    response(&mut owner, Routes::JOIN, WsResponseCode::JOINED).await;
    send(&mut owner, Routes::START, serde_json::json!({})).await;
    server.began((GameId::LANDLORD, "START")).await;

    let mut joiner = server.client().await;
    join(&mut joiner, GameId::DOMINOES, "blocked-join").await;
    server.normalized(GameId::DOMINOES, Routes::JOIN).await;
    server.assert_one_query_and_unlocked_games();

    server.probe.release.add_permits(1);
    response(&mut owner, Routes::START, WsResponseCode::OK).await;
    server.began((GameId::DOMINOES, "JOIN")).await;
    server.probe.release.add_permits(1);
    response(&mut joiner, Routes::JOIN, WsResponseCode::JOINED).await;
    assert_eq!(server.probe.calls.load(Ordering::SeqCst), 2);
    server.finish().await;
}

#[tokio::test]
async fn delayed_authorization_does_not_start_a_recreated_room_with_the_same_owner() {
    let mut server = Server::start().await;
    let mut owner = server.client().await;
    join(&mut owner, GameId::LANDLORD, "owner").await;
    response(&mut owner, Routes::JOIN, WsResponseCode::JOINED).await;
    send(&mut owner, Routes::START, serde_json::json!({})).await;
    server.began((GameId::LANDLORD, "START")).await;

    let key = "room-owner";
    {
        let mut room = server.games[0].room_service.lock().await;
        let session = room.connected_session_ids(key)[0];
        let old = room.room_identity(key).unwrap();
        room.retire_room(key, false, None).unwrap();
        room.handle_common_request_with_game_identity(
            session,
            &ClientRequest {
                route: Routes::JOIN as i32,
                data: serde_json::json!({
                    "game_id": GameId::LANDLORD, "name": "owner",
                    "password": key, "session_id": "test-session-token"
                }),
            },
            |game| game == GameId::LANDLORD,
            Some(1),
            || (GameSettings::new(1, 4), HashMap::new()),
        )
        .unwrap();
        assert_ne!(room.room_identity(key).unwrap(), old);
        assert_eq!(room.official_start_identity(session).unwrap().user_id, 1);
    }
    server.probe.release.add_permits(1);
    response(&mut owner, Routes::START, WsResponseCode::NO_PERMISSION).await;
    assert!(
        !server.games[0]
            .room_service
            .lock()
            .await
            .room_position_has_active_membership(key, 0)
    );
    server.finish().await;
}

#[tokio::test]
async fn disconnect_cancels_queued_query_before_its_constructor_runs() {
    let mut server = Server::start().await;
    let mut first = server.client().await;
    join(&mut first, GameId::DOMINOES, "blocked-first").await;
    server.began((GameId::DOMINOES, "JOIN")).await;
    let mut queued = server.client().await;
    join(&mut queued, GameId::LANDLORD, "blocked-cancelled").await;
    server.normalized(GameId::LANDLORD, Routes::JOIN).await;
    server.assert_one_query_and_unlocked_games();
    queued.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while server.stats.client_count().await != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued client disconnects without starting a query");
    server.probe.release.add_permits(1);
    response(&mut first, Routes::JOIN, WsResponseCode::JOINED).await;
    assert_eq!(server.slots.available_permits(), 1);
    assert_eq!(server.probe.calls.load(Ordering::SeqCst), 1);
    assert!(server.begun.try_recv().is_err());
    server.finish().await;
}

#[tokio::test]
async fn cancelling_active_start_admits_a_queued_join_in_another_game() {
    let mut server = Server::start().await;
    let mut owner = server.client().await;
    join(&mut owner, GameId::LANDLORD, "owner").await;
    response(&mut owner, Routes::JOIN, WsResponseCode::JOINED).await;
    send(&mut owner, Routes::START, serde_json::json!({})).await;
    server.began((GameId::LANDLORD, "START")).await;
    let mut joiner = server.client().await;
    join(&mut joiner, GameId::DOMINOES, "blocked-replacement").await;
    server.normalized(GameId::DOMINOES, Routes::JOIN).await;
    server.assert_one_query_and_unlocked_games();

    owner.close(None).await.unwrap();
    server.began((GameId::DOMINOES, "JOIN")).await;
    assert_eq!(server.probe.active.load(Ordering::SeqCst), 1);
    server.probe.release.add_permits(1);
    response(&mut joiner, Routes::JOIN, WsResponseCode::JOINED).await;
    server.finish().await;
}

#[tokio::test]
async fn stopping_runtime_cancels_active_and_queued_authorizations() {
    let mut server = Server::start().await;
    let mut first = server.client().await;
    join(&mut first, GameId::LANDLORD, "blocked-first").await;
    server.began((GameId::LANDLORD, "JOIN")).await;
    let mut queued = server.client().await;
    join(&mut queued, GameId::DOMINOES, "blocked-queued").await;
    server.normalized(GameId::DOMINOES, Routes::JOIN).await;
    server.assert_one_query_and_unlocked_games();
    let probe = Arc::clone(&server.probe);
    server.finish().await;
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}
