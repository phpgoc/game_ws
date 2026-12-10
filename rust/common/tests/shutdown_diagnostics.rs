use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use serde_json::json;
use share_type_public::{GameId, Routes};
use tokio::{
    net::TcpStream,
    sync::{Mutex, oneshot},
};
use ws_common::{
    ClientRequest, CommonGameState, Dispatch, GameHandler, GameRegistry, GameSettings, GameState,
    RoomService, RuntimeConfig, SessionId, SessionSenders, SettingsBuilderResult, SharedGameState,
    run_multi_game_runtime_until_stopped_with_ready, runtime_stop_channel,
};

const PRIVATE_MARKER: &str = "private-shutdown-room-key";

#[derive(Clone)]
struct LogBuffer(Arc<StdMutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Handler {
    game: GameId,
    context: Option<oneshot::Sender<Arc<Mutex<RoomService>>>>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        self.game
    }

    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }

    fn set_context(&mut self, _: SessionSenders, room: Arc<Mutex<RoomService>>) {
        self.context.take().unwrap().send(room).ok().unwrap();
    }
}

struct BrokenStop(Arc<StdMutex<CommonGameState>>);

impl GameState for BrokenStop {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.0.clone()
    }

    fn request_stop(&mut self) {
        panic!("injected stop callback failure");
    }
}

#[tokio::test]
async fn shutdown_counts_failed_rooms_without_exposing_keys_and_drains_accepted_work() {
    let logs = Arc::new(StdMutex::new(Vec::new()));
    let output = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || LogBuffer(output.clone()))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut registry = GameRegistry::new();
    let mut contexts = Vec::new();
    for game in [GameId::LANDLORD, GameId::DOMINOES] {
        let (context, receiver) = oneshot::channel();
        registry
            .register(Handler {
                game,
                context: Some(context),
            })
            .unwrap();
        contexts.push((game, receiver));
    }
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let mut server = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "shutdown-diagnostics",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(10),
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
    let mut states = Vec::new();
    let (release, pending) = oneshot::channel::<()>();
    let (settled, settlement) = oneshot::channel();
    let mut accepted_work = Some((pending, settled));
    for (game, context) in contexts {
        let room = context.await.unwrap();
        let mut service = room.lock().await;
        for index in 0..32 {
            let key = format!("{PRIVATE_MARKER}-{index}-{}", "secret".repeat(12));
            let dispatch = service.handle_common_request(
                index + 1,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: json!({
                        "name": "owner", "password": key, "game_id": game as i32,
                    }),
                },
                game,
                || (GameSettings::new(1, 4), HashMap::new()),
            );
            assert!(dispatch.is_some());
            let common = service.room_common_state(&key).expect("room was created");
            if index % 2 == 0 {
                service.set_room_game_state(&key, Box::new(BrokenStop(common.clone())));
            }
            states.push(common);
            if let Some((pending, settled)) = accepted_work.take() {
                service.set_room_official_match(&key, 101, HashMap::new());
                assert!(service.room_official_match(&key).unwrap().spawn_settlement(
                    move |_| async move {
                        pending.await.unwrap();
                        settled.send(()).unwrap();
                    }
                ));
            }
        }
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(3), async {
        while states
            .iter()
            .any(|state| !state.lock().unwrap().stop_requested)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all healthy and failed room states are stopped");
    assert!(
        !server.is_finished(),
        "accepted settlement is still pending"
    );
    release.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), &mut server)
        .await
        .unwrap()
        .unwrap()
        .err()
        .expect("failed room callbacks must fail shutdown");
    settlement.await.expect("accepted settlement is drained");
    let error = format!("{error:#}");
    assert!(error.contains("in 32 room(s)"), "{error}");
    assert!(
        !error.contains(PRIVATE_MARKER),
        "shutdown error exposes room keys: {error}"
    );
    assert!(
        error.len() < 256,
        "shutdown error must not grow with room keys"
    );
    let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        !logs.contains(PRIVATE_MARKER),
        "shutdown tracing exposes room keys: {logs}"
    );
    assert_eq!(logs.matches("game stop callback panicked").count(), 32);
    assert!(
        logs.len() < 8192,
        "shutdown diagnostics have bounded fields"
    );
    assert_eq!(stats.client_count().await, 0);
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}
