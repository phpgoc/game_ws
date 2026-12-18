use super::*;
use crate::{CommonGameState, GameState};
use share_type_public::{Routes, WsCode};
use std::sync::Mutex as StdMutex;
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
enum Failure {
    Add,
    Avatar,
    ClearDisconnected,
    AfterAdd,
}

struct BrokenJoin {
    common: Arc<StdMutex<CommonGameState>>,
    failure: Failure,
}

struct Handler;

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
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

async fn next_json(
    client: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                break serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .expect("existing owner must learn that the damaged room was retired")
}

impl GameState for BrokenJoin {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.common.clone()
    }
    fn add_player(&mut self, position: usize, session: SessionId, name: &str) {
        let mut common = self.common.lock().unwrap();
        common.add_player(position, session, name);
        assert!(
            !matches!(self.failure, Failure::Add),
            "injected JOIN roster failure"
        );
        drop(common);
        assert!(
            !matches!(self.failure, Failure::AfterAdd),
            "injected JOIN failure after releasing the roster lock"
        );
    }
    fn clear_disconnected_position(&mut self, position: usize) {
        let mut common = self.common.lock().unwrap();
        common.clear_disconnected_position(position);
        assert!(
            !matches!(self.failure, Failure::ClearDisconnected),
            "injected rejoin failure"
        );
    }
    fn set_avatar(&mut self, position: usize, avatar: &str) {
        let mut common = self.common.lock().unwrap();
        common.set_avatar(position, avatar);
        assert!(
            !matches!(self.failure, Failure::Avatar),
            "injected JOIN avatar failure"
        );
    }
}

#[tokio::test]
async fn join_roster_failure_retires_room_before_the_guest_session_is_bound() {
    assert_join_failure(Failure::Add, false).await;
}

#[tokio::test]
async fn join_avatar_failure_retires_room_before_the_guest_session_is_bound() {
    assert_join_failure(Failure::Avatar, false).await;
}

#[tokio::test]
async fn join_failure_without_poison_still_retires_the_partially_changed_room() {
    assert_join_failure(Failure::AfterAdd, false).await;
}

#[tokio::test]
async fn rejoin_roster_failure_retires_room_before_the_new_session_is_bound() {
    assert_join_failure(Failure::Add, true).await;
}

#[tokio::test]
async fn rejoin_flag_failure_retires_room_after_replacing_the_old_session() {
    assert_join_failure(Failure::ClearDisconnected, true).await;
}

#[tokio::test]
async fn failed_join_retirement_preserves_a_room_owned_by_another_game() {
    assert_retirement_target_is_checked(true).await;
}

#[tokio::test]
async fn failed_join_retirement_preserves_another_room_when_actor_is_already_bound() {
    assert_retirement_target_is_checked(false).await;
}

async fn assert_retirement_target_is_checked(wrong_game: bool) {
    let mut room = RoomService::default();
    for (session, key) in [(1, "bound"), (2, "target")] {
        room.handle_common_request(session, &ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({"name":key, "password":key, "game_id":GameId::LANDLORD as i32}),
        }, GameId::LANDLORD, || (GameSettings::new(1, 4), HashMap::new())).unwrap();
    }
    let join = serde_json::from_value(serde_json::json!({
        "name":"joining", "password":"target",
        "game_id":if wrong_game { GameId::DOMINOES } else { GameId::LANDLORD },
    }))
    .unwrap();
    let senders = Arc::new(Mutex::new(HashMap::new()));
    super::super::super::lifecycle::retire_failed_join(
        &mut room,
        &senders,
        if wrong_game { 3 } else { 1 },
        &join,
    )
    .await;
    assert!(room.room_exists("target"));
    assert_eq!(room.room_key_of(1).as_deref(), Some("bound"));
    assert_eq!(room.room_key_of(2).as_deref(), Some("target"));
    assert!(
        !room
            .room_common_state("target")
            .unwrap()
            .lock()
            .unwrap()
            .stop_requested
    );
}

async fn assert_join_failure(failure: Failure, rejoining: bool) {
    let mut registry = GameRegistry::new();
    registry.register(Handler).unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "join-mutation-failure",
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
    let (mut owner, _) = connect_async(&url).await.unwrap();
    let (mut guest, _) = connect_async(&url).await.unwrap();
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    for (client, name, key) in [
        (&mut owner, "owner", "faulty"),
        (&mut healthy, "healthy", "healthy"),
    ] {
        assert_eq!(
            request(
                client,
                Routes::JOIN as i32,
                serde_json::json!({"name":name, "password":key, "game_id":GameId::LANDLORD as i32, "session_id":format!("fixture-{name}")})
            )
            .await["code"],
            WsResponseCode::JOINED as i32
        );
    }
    if rejoining {
        let joined = request(&mut guest, Routes::JOIN as i32, serde_json::json!({"name":"guest", "password":"faulty", "game_id":GameId::LANDLORD as i32})).await;
        assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
        assert_eq!(next_json(&mut owner).await["data"]["is_active"], true);
        guest.close(None).await.unwrap();
        assert_eq!(next_json(&mut owner).await["data"]["is_active"], false);
        guest = connect_async(&url).await.unwrap().0;
    }
    let (create, creation) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let (settle, settled) = oneshot::channel();
    let common = {
        let mut room = service.lock().await;
        room.spawn_room_official_match(
            "faulty",
            |_, _| async move {
                creation.await.unwrap();
                Some((103, HashMap::new()))
            },
            move |id| async move {
                finish.send(id).unwrap();
            },
        );
        assert!(
            room.room_official_match("faulty")
                .unwrap()
                .spawn_settlement(move |handle| async move {
                    settle.send(handle.wait().await.unwrap().id).unwrap();
                })
        );
        let common = room.room_common_state("faulty").unwrap();
        room.set_room_game_state(
            "faulty",
            Box::new(BrokenJoin {
                common: common.clone(),
                failure,
            }),
        );
        common
    };
    let rejoin_token = service
        .lock()
        .await
        .rejoin_token_for_name("faulty", "guest");
    let mut guest_join = serde_json::json!({
        "name": "guest", "password": "faulty", "game_id": GameId::LANDLORD as i32
    });
    if let Some(rejoin_token) = rejoin_token {
        guest_join["rejoin_token"] = serde_json::Value::String(rejoin_token);
    }
    guest
        .send(Message::Text(
            serde_json::json!({"route":Routes::JOIN as i32, "data":guest_join})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let event = next_json(&mut owner).await;
    assert_eq!(
        event["code"],
        WsCode::DISBAND as i32,
        "no partial JOIN may escape"
    );
    assert!(!service.lock().await.room_exists("faulty"));
    assert_eq!(common.is_poisoned(), !matches!(failure, Failure::AfterAdd));
    assert!(
        common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop_requested
    );
    assert_eq!(
        request(&mut healthy, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    assert_eq!(request(&mut owner, Routes::JOIN as i32, serde_json::json!({"name":"owner", "password":"faulty", "game_id":GameId::LANDLORD as i32})).await["code"], WsResponseCode::JOINED as i32);
    assert!(
        !service
            .lock()
            .await
            .room_common_state("faulty")
            .unwrap()
            .is_poisoned()
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = guest.next().await {
            assert!(
                !matches!(frame, Message::Text(_)),
                "failed JOIN cannot receive success or partial events"
            );
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await
    .expect("failed JOIN transport must close");
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed provisional session is removed");
    stop.stop();
    let mut server = server;
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut server)
            .await
            .is_err(),
        "stop must wait for already accepted official tasks"
    );
    create.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(finished.await.unwrap(), 103);
    assert_eq!(settled.await.unwrap(), 103);
    assert_eq!(stats.client_count().await, 0);
}
