use super::*;
use crate::{CommonGameState, GameState};
use share_type_public::Routes;
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

type Common = Arc<StdMutex<CommonGameState>>;
type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

#[derive(Clone, Copy)]
enum Failure {
    Factory,
    AddPlayer,
    Avatar,
    AfterAdd,
}

struct PartialState {
    common: Common,
    failure: Failure,
}

impl GameState for PartialState {
    fn shared_common_state(&self) -> Common {
        self.common.clone()
    }
    fn add_player(&mut self, position: usize, session: SessionId, name: &str) {
        let mut common = self.common.lock().unwrap();
        common.add_player(position, session, name);
        assert!(
            !matches!(self.failure, Failure::AddPlayer),
            "injected initial roster failure"
        );
        drop(common);
        assert!(
            !matches!(self.failure, Failure::AfterAdd),
            "injected failure after initial roster update"
        );
    }
    fn set_avatar(&mut self, position: usize, avatar: &str) {
        let mut common = self.common.lock().unwrap();
        common.set_avatar(position, avatar);
        assert!(
            !matches!(self.failure, Failure::Avatar),
            "injected initial avatar failure"
        );
    }
}

struct Handler {
    armed: Arc<AtomicBool>,
    builds: Arc<AtomicUsize>,
    failure: Failure,
    produced: tokio::sync::mpsc::UnboundedSender<Common>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        let failing = self.armed.swap(false, Ordering::SeqCst);
        assert!(
            !(failing && matches!(self.failure, Failure::Factory)),
            "injected state factory failure"
        );
        let common = Arc::new(StdMutex::new(CommonGameState::default()));
        self.produced.send(common.clone()).unwrap();
        if failing {
            Box::new(PartialState {
                common,
                failure: self.failure,
            })
        } else {
            Box::new(SharedGameState::from_common(common))
        }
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

async fn join(client: &mut Client, key: &str, name: &str) -> Value {
    request(client, Routes::JOIN as i32, serde_json::json!({
        "game_id":GameId::LANDLORD as i32, "password":key, "name":name, "avatar_url":"fixture-avatar",
    })).await
}

#[tokio::test]
async fn failed_state_factory_does_not_leave_a_joinable_placeholder_room() {
    assert_initialization_failure(Failure::Factory).await;
}
#[tokio::test]
async fn failed_initial_roster_is_stopped_and_does_not_leave_a_placeholder_room() {
    assert_initialization_failure(Failure::AddPlayer).await;
}
#[tokio::test]
async fn failed_initial_avatar_is_stopped_and_does_not_leave_a_placeholder_room() {
    assert_initialization_failure(Failure::Avatar).await;
}
#[tokio::test]
async fn failed_initialization_without_poison_stops_and_retires_the_partial_state() {
    assert_initialization_failure(Failure::AfterAdd).await;
}

async fn assert_initialization_failure(failure: Failure) {
    let armed = Arc::new(AtomicBool::new(false));
    let builds = Arc::new(AtomicUsize::new(0));
    let (produced, mut states) = tokio::sync::mpsc::unbounded_channel();
    let mut registry = GameRegistry::new();
    registry
        .register(Handler {
            armed: armed.clone(),
            builds: builds.clone(),
            failure,
            produced,
        })
        .unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "initial-state-failure",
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
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    assert_eq!(
        join(&mut healthy, "healthy", "healthy").await["code"],
        WsResponseCode::JOINED as i32
    );
    let healthy_state = states.try_recv().unwrap();
    let (mut failed, _) = connect_async(&url).await.unwrap();
    armed.store(true, Ordering::SeqCst);
    failed.send(Message::Text(serde_json::json!({"route":Routes::JOIN as i32, "data":{
        "game_id":GameId::LANDLORD as i32, "name":"failed-owner", "password":"retry", "avatar_url":"fixture-avatar",
    }}).to_string().into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = failed.next().await {
            assert!(
                !matches!(frame, Message::Text(_)),
                "initialization failure cannot acknowledge a successful JOIN"
            );
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
        while stats.client_count().await != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed initialization connection must be cleaned up");
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    assert!(
        !service.lock().await.room_exists("retry"),
        "failed initialization must not leave a room that skips its factory on the next JOIN"
    );
    if !matches!(failure, Failure::Factory) {
        let partial = states.try_recv().unwrap();
        assert_eq!(partial.is_poisoned(), !matches!(failure, Failure::AfterAdd));
        assert!(
            partial
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stop_requested,
            "partially constructed game state must be stopped before release"
        );
    }
    assert!(!healthy_state.lock().unwrap().stop_requested);
    assert_eq!(
        request(&mut healthy, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    let (mut recreated, _) = connect_async(&url).await.unwrap();
    let response = join(&mut recreated, "retry", "new-owner").await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    assert_eq!(response["data"]["self_position"], 0);
    assert_eq!(response["data"]["existing_members"], serde_json::json!([]));
    assert_eq!(
        builds.load(Ordering::SeqCst),
        3,
        "retry must construct the concrete game state again"
    );
    let rebuilt = states.try_recv().unwrap();
    assert!(Arc::ptr_eq(
        &rebuilt,
        &service.lock().await.room_common_state("retry").unwrap()
    ));
    {
        let current = rebuilt.lock().unwrap();
        assert_eq!(current.players.len(), 1);
        assert_eq!(current.players[&0].1, "new-owner");
        assert_eq!(current.player_avatar(0), "fixture-avatar");
        assert!(!current.stop_requested);
    }
    assert_eq!(
        request(&mut recreated, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}
