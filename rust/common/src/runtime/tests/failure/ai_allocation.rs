use super::*;
use crate::{CommonGameState, GameState};
use share_type_public::{Routes, WsCode};
use std::sync::Mutex as StdMutex;

type Common = Arc<StdMutex<CommonGameState>>;
type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

struct BrokenRoster {
    common: Common,
    getter_panics: bool,
}
impl GameState for BrokenRoster {
    fn shared_common_state(&self) -> Common {
        self.common.clone()
    }
    fn players(&self) -> HashMap<usize, (SessionId, String)> {
        assert!(!self.getter_panics, "unrelated roster getter failed");
        self.common.lock().unwrap().players.clone()
    }
}

struct Handler;
impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn supports_ai_players(&self) -> bool {
        true
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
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

async fn join(client: &mut Client, name: &str, key: &str) -> Value {
    request(
        client,
        Routes::JOIN as i32,
        serde_json::json!({
            "game_id":GameId::LANDLORD as i32, "name":name, "password":key,
        }),
    )
    .await
}

async fn event(client: &mut Client) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .expect("room event must be delivered")
}

#[tokio::test]
async fn healthy_ai_request_survives_unrelated_roster_failure_and_notifies_its_members() {
    assert_isolation(true).await;
}

#[tokio::test]
async fn healthy_ai_request_survives_unrelated_poison_and_notifies_its_members() {
    assert_isolation(false).await;
}

async fn assert_isolation(getter_panics: bool) {
    let mut registry = GameRegistry::new();
    registry.register(Handler).unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "ai-allocation-isolation",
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
    let (mut target, _) = connect_async(&url).await.unwrap();
    let (mut target_peer, _) = connect_async(&url).await.unwrap();
    let (mut broken_owner, _) = connect_async(&url).await.unwrap();
    let (mut broken_guest, _) = connect_async(&url).await.unwrap();
    for (client, name, key) in [
        (&mut target, "target", "target"),
        (&mut target_peer, "target-peer", "target"),
        (&mut broken_owner, "broken-owner", "broken"),
        (&mut broken_guest, "broken-guest", "broken"),
    ] {
        assert_eq!(
            join(client, name, key).await["code"],
            WsResponseCode::JOINED as i32
        );
    }
    assert_eq!(event(&mut target).await["code"], WsCode::JOIN as i32);
    assert_eq!(event(&mut broken_owner).await["code"], WsCode::JOIN as i32);
    let broken = {
        let mut service = service.lock().await;
        let common = service.room_common_state("broken").unwrap();
        if !getter_panics {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let _guard = common.lock().unwrap();
                panic!("unrelated common poison");
            }));
        }
        service.set_room_game_state(
            "broken",
            Box::new(BrokenRoster {
                common: common.clone(),
                getter_panics,
            }),
        );
        common
    };
    let response = request(
        &mut target,
        Routes::ADD_AI as i32,
        serde_json::json!({"count":2,"request_id":"ai-isolation"}),
    )
    .await;
    assert_eq!(response["code"], WsResponseCode::OK as i32);
    assert_eq!(response["request_id"], "ai-isolation");
    for _ in 0..2 {
        let joined = event(&mut target_peer).await;
        assert_eq!(joined["code"], WsCode::JOIN as i32);
        assert_eq!(joined["data"]["is_ai"], true);
    }
    for client in [&mut broken_owner, &mut broken_guest] {
        let disband = event(client).await;
        assert_eq!(disband["code"], WsCode::DISBAND as i32);
        assert!(disband.get("route").is_none());
    }
    assert_eq!(
        stats.client_count().await,
        4,
        "unrelated failure must not close healthy or retired-room sockets"
    );
    {
        let room = service.lock().await;
        assert!(!room.room_exists("broken"));
        let target = room.room_common_state("target").unwrap();
        let target = target.lock().unwrap();
        assert_eq!(target.players.len(), 4);
        assert_eq!(target.ai_positions.len(), 2);
        assert!(!target.stop_requested);
    }
    assert_eq!(broken.is_poisoned(), !getter_panics);
    assert!(
        broken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop_requested
    );
    let rebuilt = join(&mut broken_owner, "new-owner", "broken").await;
    assert_eq!(rebuilt["code"], WsResponseCode::JOINED as i32);
    assert_eq!(rebuilt["data"]["self_position"], 0);
    assert_eq!(rebuilt["data"]["existing_members"], serde_json::json!([]));
    assert_eq!(
        join(&mut broken_guest, "new-guest", "broken").await["code"],
        WsResponseCode::JOINED as i32
    );
    for client in [
        &mut target,
        &mut target_peer,
        &mut broken_owner,
        &mut broken_guest,
    ] {
        assert_eq!(
            request(client, 5902, serde_json::json!({})).await["code"],
            WsResponseCode::OK as i32
        );
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}
