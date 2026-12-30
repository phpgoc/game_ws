use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::sync_channel,
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use share_type_public::{CommonEvent, GameId, Routes, WsCode, WsResponseCode};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use ws_common::{
    ClientRequest, Delivery, Dispatch, GameHandler, GameRegistry, GameSettings, JoinAuthorization,
    JoinAuthorizationFuture, OfficialStartIdentity, OutboundPayload, RoomService, RuntimeConfig,
    SessionId, SharedGameState, StartAuthorizationFuture,
    run_multi_game_runtime_until_stopped_with_ready, run_room_runtime_until_stopped_with_ready,
    runtime_stop_channel,
};

struct RuntimeHandler;

#[path = "runtime_ws/join_atomicity.rs"]
mod join_atomicity;

struct FloodRuntimeHandler;

impl GameHandler for RuntimeHandler {
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _room_service: &mut RoomService,
        _session_id: SessionId,
        _request: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
}

impl GameHandler for FloodRuntimeHandler {
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _room_service: &mut RoomService,
        session_id: SessionId,
        _request: ClientRequest,
    ) -> Dispatch {
        let data = serde_json::json!({"payload": "x".repeat(64 * 1024)});
        Dispatch {
            messages: (0..300)
                .map(|_| Delivery {
                    recipient: session_id,
                    payload: OutboundPayload::Event(CommonEvent {
                        code: WsCode::MESSAGE as i32,
                        data: data.clone(),
                    }),
                })
                .collect(),
        }
    }
}

struct DeniedRuntimeHandler;

struct ExistingRoomAuthorizationHandler;

impl GameHandler for DeniedRuntimeHandler {
    fn authorize_join(&self, _join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        Box::pin(async {
            JoinAuthorization {
                can_create_room: false,
                can_join_existing_room: false,
                has_active_membership: false,
                user_id: None,
            }
        })
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _room_service: &mut RoomService,
        _session_id: SessionId,
        _request: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
}

impl GameHandler for ExistingRoomAuthorizationHandler {
    fn authorize_join(&self, join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        let authorization = match join.session_id.as_str() {
            "valid-owner" | "owner-renewed" => JoinAuthorization {
                can_create_room: true,
                can_join_existing_room: true,
                has_active_membership: true,
                user_id: Some(1),
            },
            "valid-nonmember" | "guest-renewed" => JoinAuthorization {
                can_create_room: false,
                can_join_existing_room: true,
                has_active_membership: false,
                user_id: Some(2),
            },
            _ => JoinAuthorization {
                can_create_room: false,
                can_join_existing_room: false,
                has_active_membership: false,
                user_id: None,
            },
        };
        Box::pin(async move { authorization })
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _room_service: &mut RoomService,
        _session_id: SessionId,
        _request: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
}

struct GameRouteRuntimeHandler;

struct RegistryRuntimeHandler {
    game_id: GameId,
}

impl GameHandler for RegistryRuntimeHandler {
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        self.game_id
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room_service.error_response(session_id, request.route, WsResponseCode::OK)
    }
}

impl GameHandler for GameRouteRuntimeHandler {
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room_service.error_response(session_id, request.route, WsResponseCode::OK)
    }
}

struct MembershipRuntimeHandler {
    context_was_set: Arc<AtomicBool>,
    membership_seen_by_hook: Arc<AtomicBool>,
}

struct StartMembershipRuntimeHandler {
    current_membership: Arc<AtomicBool>,
}

impl GameHandler for StartMembershipRuntimeHandler {
    fn authorize_join(&self, _join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        Box::pin(async {
            JoinAuthorization {
                can_create_room: true,
                can_join_existing_room: true,
                has_active_membership: true,
                user_id: Some(7),
            }
        })
    }

    fn requires_start_membership_refresh(&self) -> bool {
        true
    }

    fn refresh_start_membership(
        &self,
        identity: OfficialStartIdentity,
    ) -> StartAuthorizationFuture {
        let current_membership = Arc::clone(&self.current_membership);
        Box::pin(async move {
            assert_eq!(identity.user_id, 7);
            let active = current_membership.load(Ordering::SeqCst);
            JoinAuthorization {
                user_id: Some(7),
                can_create_room: active,
                has_active_membership: active,
                ..JoinAuthorization::ALLOW_NONMEMBER
            }
        })
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::DOMINOES
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room_service.error_response(session_id, request.route, WsResponseCode::OK)
    }
}

impl GameHandler for MembershipRuntimeHandler {
    fn authorize_join(&self, _join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        Box::pin(async {
            JoinAuthorization {
                can_create_room: true,
                can_join_existing_room: true,
                has_active_membership: true,
                user_id: Some(1),
            }
        })
    }

    fn after_common_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: &ClientRequest,
        _dispatch: &mut Dispatch,
    ) {
        if request.route != Routes::JOIN as i32 {
            return;
        }
        let has_membership = room_service
            .room_key_of(session_id)
            .is_some_and(|room_key| room_service.room_position_has_active_membership(&room_key, 0));
        self.membership_seen_by_hook
            .store(has_membership, Ordering::SeqCst);
    }

    fn supports_ai_players(&self) -> bool {
        true
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _room_service: &mut RoomService,
        _session_id: SessionId,
        _request: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }

    fn set_context(
        &mut self,
        _senders: ws_common::SessionSenders,
        _room_service: Arc<tokio::sync::Mutex<RoomService>>,
    ) {
        self.context_was_set.store(true, Ordering::SeqCst);
    }
}

async fn wait_for_client_count(stats: &ws_common::RuntimeStats, expected: usize) {
    for _ in 0..50 {
        if stats.client_count().await == expected {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(stats.client_count().await, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_game_runtime_binds_joined_game_and_isolates_rooms() {
    let mut registry = GameRegistry::new();
    registry
        .register(RegistryRuntimeHandler {
            game_id: GameId::LANDLORD,
        })
        .expect("register landlord handler");
    registry
        .register(RegistryRuntimeHandler {
            game_id: GameId::SHENYANG_MAHJONG,
        })
        .expect("register mahjong handler");

    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-multi-game-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        registry,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let (mut landlord, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect landlord client");
    landlord
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "alice", "password": "shared-room", "game_id": GameId::LANDLORD as i32}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send landlord join");
    let landlord_join = timeout(Duration::from_secs(1), async {
        loop {
            if let Some(Ok(Message::Text(text))) = landlord.next().await {
                break text;
            }
        }
    })
    .await
    .expect("landlord join response");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&landlord_join).unwrap()["code"],
        WsResponseCode::JOINED as i32
    );

    let (mut mahjong, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect mahjong client");
    mahjong
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "bob", "password": "shared-room", "game_id": GameId::SHENYANG_MAHJONG as i32}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send mahjong join");
    let mahjong_join = timeout(Duration::from_secs(1), async {
        loop {
            if let Some(Ok(Message::Text(text))) = mahjong.next().await {
                break text;
            }
        }
    })
    .await
    .expect("mahjong join response");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&mahjong_join).unwrap()["code"],
        WsResponseCode::JOINED as i32
    );
    assert_eq!(stats.room_count().await, 2);

    let (mut retry, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect retry client");
    retry
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {"password": "shared-room", "game_id": GameId::LANDLORD as i32}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send malformed join");
    let malformed = timeout(Duration::from_secs(1), async {
        loop {
            if let Some(Ok(Message::Text(text))) = retry.next().await {
                break text;
            }
        }
    })
    .await
    .expect("malformed join response");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&malformed).unwrap()["code"],
        WsResponseCode::ERROR_FORMAT as i32
    );

    retry
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "carol", "password": "shared-room", "game_id": GameId::SHENYANG_MAHJONG as i32}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("retry join with another game");
    let retried = timeout(Duration::from_secs(1), async {
        loop {
            if let Some(Ok(Message::Text(text))) = retry.next().await {
                break text;
            }
        }
    })
    .await
    .expect("retry join response");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&retried).unwrap()["code"],
        WsResponseCode::JOINED as i32
    );

    landlord
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "alice", "password": "shared-room", "game_id": GameId::SHENYANG_MAHJONG as i32}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send game switch join");
    let switched = timeout(Duration::from_secs(1), async {
        loop {
            if let Some(Ok(Message::Text(text))) = landlord.next().await {
                break text;
            }
        }
    })
    .await
    .expect("game switch response");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&switched).unwrap()["code"],
        WsResponseCode::WRONG_GAME as i32
    );

    landlord.close(None).await.expect("close landlord client");
    mahjong.close(None).await.expect("close mahjong client");
    retry.close(None).await.expect("close retry client");
    wait_for_client_count(&stats, 0).await;
    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_keeps_a_room_for_rejoin_after_the_last_client_disconnects() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-integration-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        RuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");
    wait_for_client_count(&stats, 1).await;
    client
        .send(Message::Ping(Vec::new().into()))
        .await
        .expect("send ping");
    client
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {
                    "name": "runtime owner",
                    "password": "runtime-room",
                    "game_id": GameId::LANDLORD as i32,
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send join");

    let response = timeout(Duration::from_secs(1), async {
        loop {
            match client
                .next()
                .await
                .expect("websocket frame")
                .expect("frame valid")
            {
                Message::Text(text) => break text,
                Message::Pong(_) | Message::Ping(_) => continue,
                frame => panic!("unexpected join response frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("join response arrives");
    let response: serde_json::Value = serde_json::from_str(&response).expect("join response json");
    assert_eq!(response["route"], Routes::JOIN as i32);
    assert_eq!(stats.room_count().await, 1);
    let rejoin_token = response["data"]["rejoin_token"]
        .as_str()
        .expect("JOIN returns a rejoin token")
        .to_owned();

    client.close(None).await.expect("close client");
    wait_for_client_count(&stats, 0).await;
    assert_eq!(stats.room_count().await, 1);

    let (mut rejoined, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("reconnect websocket client");
    rejoined
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {
                    "name": "runtime owner",
                    "password": "runtime-room",
                    "game_id": GameId::LANDLORD as i32,
                    "rejoin_token": rejoin_token,
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send rejoin");
    let rejoin_response = timeout(Duration::from_secs(1), async {
        loop {
            match rejoined
                .next()
                .await
                .expect("rejoin frame")
                .expect("valid frame")
            {
                Message::Text(text) => break text,
                Message::Pong(_) | Message::Ping(_) => continue,
                frame => panic!("unexpected rejoin response frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("rejoin response arrives");
    let rejoin_response: serde_json::Value =
        serde_json::from_str(&rejoin_response).expect("rejoin response json");
    assert_eq!(rejoin_response["route"], Routes::JOIN as i32);
    assert_eq!(rejoin_response["code"], WsResponseCode::JOINED as i32);

    rejoined.close(None).await.expect("close rejoined client");
    wait_for_client_count(&stats, 0).await;
    stop.stop();
    let stopped = server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
    assert_eq!(stopped.room_count().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_rejects_join_without_game_id_without_creating_a_room() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-missing-game-id-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        RuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");
    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");
    client
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "owner", "password": "missing-game-id"}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send join without game_id");

    let response = timeout(Duration::from_secs(1), async {
        loop {
            match client
                .next()
                .await
                .expect("websocket frame")
                .expect("frame valid")
            {
                Message::Text(text) => break text,
                Message::Pong(_) | Message::Ping(_) => continue,
                frame => panic!("unexpected join response frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("join error response arrives");
    let response: serde_json::Value = serde_json::from_str(&response).expect("response json");
    assert_eq!(response["route"], Routes::JOIN as i32);
    assert_eq!(response["code"], WsResponseCode::ERROR_FORMAT as i32);
    assert_eq!(stats.room_count().await, 0);

    client.close(None).await.expect("close client");
    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_applies_join_authorization_before_creating_a_room() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-authorization-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        DeniedRuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");
    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");
    client
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {
                    "name": "non member",
                    "password": "member-room",
                    "game_id": GameId::LANDLORD as i32,
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send denied join");
    let response = timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await.expect("frame").expect("valid frame") {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected denied-join frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("authorization response arrives");
    let response: serde_json::Value = serde_json::from_str(&response).expect("response json");
    assert_eq!(response["route"], Routes::JOIN as i32);
    assert_eq!(response["code"], WsResponseCode::NO_PERMISSION as i32);
    assert_eq!(stats.room_count().await, 0);

    client.close(None).await.expect("close client");
    wait_for_client_count(&stats, 0).await;
    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_allows_authenticated_nonmembers_but_rejects_unauthenticated_room_joins() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-existing-room-authorization-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        ExistingRoomAuthorizationHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let (mut owner, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect owner");
    let (mut guest, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect nonmember guest");
    let (mut unauthenticated, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect unauthenticated guest");

    for (client, name, session_id) in [
        (&mut owner, "owner", "valid-owner"),
        (&mut guest, "guest", "valid-nonmember"),
        (&mut unauthenticated, "intruder", "invalid-session"),
    ] {
        client
            .send(Message::Text(
                serde_json::json!({
                    "route": Routes::JOIN as i32,
                    "data": {
                        "name": name,
                        "password": "authorized-room",
                        "game_id": GameId::LANDLORD as i32,
                        "session_id": session_id,
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send join");
        let response = timeout(Duration::from_secs(1), async {
            loop {
                match client.next().await.expect("frame").expect("valid frame") {
                    Message::Text(text) => break text,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    frame => panic!("unexpected join response: {frame:?}"),
                }
            }
        })
        .await
        .expect("join response arrives");
        let response: serde_json::Value = serde_json::from_str(&response).expect("response json");
        if session_id == "invalid-session" {
            assert_eq!(response["code"], WsResponseCode::NO_PERMISSION as i32);
        } else {
            assert_eq!(response["code"], WsResponseCode::JOINED as i32);
        }
    }
    assert_eq!(stats.room_count().await, 1);

    owner.close(None).await.expect("close owner");
    guest.close(None).await.expect("close guest");
    unauthenticated
        .close(None)
        .await
        .expect("close unauthenticated guest");
    wait_for_client_count(&stats, 0).await;
    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_dispatches_non_common_routes_to_the_game_handler() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-game-route-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        GameRouteRuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");
    client
        .send(Message::Text(
            serde_json::json!({"route": 123_456, "data": {"move": "test"}})
                .to_string()
                .into(),
        ))
        .await
        .expect("send game route");
    let response = timeout(Duration::from_secs(1), async {
        loop {
            match client
                .next()
                .await
                .expect("websocket frame")
                .expect("valid frame")
            {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected game response frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("game response arrives");
    let response: serde_json::Value = serde_json::from_str(&response).expect("response json");
    assert_eq!(response["route"], 123_456);
    assert_eq!(response["code"], WsResponseCode::OK as i32);

    client.close(None).await.expect("close client");
    wait_for_client_count(&stats, 0).await;
    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_propagates_join_membership_before_running_common_hooks() {
    let context_was_set = Arc::new(AtomicBool::new(false));
    let membership_seen_by_hook = Arc::new(AtomicBool::new(false));
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-membership-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        MembershipRuntimeHandler {
            context_was_set: Arc::clone(&context_was_set),
            membership_seen_by_hook: Arc::clone(&membership_seen_by_hook),
        },
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");
    assert!(context_was_set.load(Ordering::SeqCst));

    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");
    client
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {
                    "name": "member",
                    "password": "membership-room",
                    "game_id": GameId::LANDLORD as i32,
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send member join");
    let response = timeout(Duration::from_secs(1), async {
        loop {
            match client
                .next()
                .await
                .expect("websocket frame")
                .expect("valid frame")
            {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected membership response frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("join response arrives");
    let response: serde_json::Value = serde_json::from_str(&response).expect("response json");
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    assert!(membership_seen_by_hook.load(Ordering::SeqCst));

    client.close(None).await.expect("close client");
    wait_for_client_count(&stats, 0).await;
    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_refreshes_official_membership_before_start() {
    let current_membership = Arc::new(AtomicBool::new(true));
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-start-membership-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        StartMembershipRuntimeHandler {
            current_membership: Arc::clone(&current_membership),
        },
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");
    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");

    client
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {
                    "name": "owner",
                    "password": "start-membership-room",
                    "game_id": GameId::DOMINOES as i32,
                    "session_id": "owner-session"
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send owner join");
    let join_response = timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await.expect("frame").expect("valid frame") {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected join frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("join response arrives");
    let join_response: serde_json::Value =
        serde_json::from_str(&join_response).expect("join response json");
    assert_eq!(join_response["code"], WsResponseCode::JOINED as i32);

    client
        .send(Message::Text(
            serde_json::json!({"route": Routes::PAUSE as i32, "data": {}})
                .to_string()
                .into(),
        ))
        .await
        .expect("pause room before start");
    let pause_response = timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await.expect("frame").expect("valid frame") {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected pause frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("pause response arrives");
    let pause_response: serde_json::Value =
        serde_json::from_str(&pause_response).expect("pause response json");
    assert_eq!(pause_response["route"], Routes::PAUSE as i32);
    assert_eq!(pause_response["code"], WsResponseCode::OK as i32);

    client
        .send(Message::Text(
            serde_json::json!({"route": Routes::START as i32, "data": {}})
                .to_string()
                .into(),
        ))
        .await
        .expect("send start while paused");
    let paused_start_response = timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await.expect("frame").expect("valid frame") {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected paused start frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("paused start response arrives");
    let paused_start_response: serde_json::Value =
        serde_json::from_str(&paused_start_response).expect("paused start response json");
    assert_eq!(paused_start_response["route"], Routes::START as i32);
    assert_eq!(
        paused_start_response["code"],
        WsResponseCode::NO_PERMISSION as i32
    );

    client
        .send(Message::Text(
            serde_json::json!({"route": Routes::RESUME as i32, "data": {}})
                .to_string()
                .into(),
        ))
        .await
        .expect("resume room after paused start check");
    let resume_response = timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await.expect("frame").expect("valid frame") {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected resume frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("resume response arrives");
    let resume_response: serde_json::Value =
        serde_json::from_str(&resume_response).expect("resume response json");
    assert_eq!(resume_response["route"], Routes::RESUME as i32);
    assert_eq!(resume_response["code"], WsResponseCode::OK as i32);

    current_membership.store(false, Ordering::SeqCst);
    client
        .send(Message::Text(
            serde_json::json!({"route": Routes::START as i32, "data": {}})
                .to_string()
                .into(),
        ))
        .await
        .expect("send start after membership expires");
    let expired_response = timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await.expect("frame").expect("valid frame") {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected expired start frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("expired membership response arrives");
    let expired_response: serde_json::Value =
        serde_json::from_str(&expired_response).expect("expired response json");
    assert_eq!(expired_response["route"], Routes::START as i32);
    assert_eq!(
        expired_response["code"],
        WsResponseCode::NO_PERMISSION as i32
    );

    current_membership.store(true, Ordering::SeqCst);
    client
        .send(Message::Text(
            serde_json::json!({"route": Routes::START as i32, "data": {}})
                .to_string()
                .into(),
        ))
        .await
        .expect("send start after membership purchase");
    let renewed_response = timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await.expect("frame").expect("valid frame") {
                Message::Text(text) => break text,
                Message::Ping(_) | Message::Pong(_) => continue,
                frame => panic!("unexpected renewed start frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("renewed membership response arrives");
    let renewed_response: serde_json::Value =
        serde_json::from_str(&renewed_response).expect("renewed response json");
    assert_eq!(renewed_response["route"], Routes::START as i32);
    assert_eq!(renewed_response["code"], WsResponseCode::OK as i32);

    client.close(None).await.expect("close client");
    wait_for_client_count(&stats, 0).await;
    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_times_out_idle_connections_and_rate_limits_control_frames() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-timeout-rate-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_millis(100),
            heartbeat_interval: Duration::from_secs(60),
        },
        RuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let (mut idle_client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect idle client");
    let _ = timeout(Duration::from_secs(1), idle_client.next())
        .await
        .expect("idle connection terminates");
    wait_for_client_count(&stats, 0).await;

    let (mut busy_client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect busy client");
    busy_client
        .send(Message::Binary(vec![1, 2].into()))
        .await
        .expect("send ignored binary frame");
    for _ in 0..61 {
        busy_client
            .send(Message::Ping(Vec::new().into()))
            .await
            .expect("send control frame");
    }
    // The runtime intentionally drops its writer after queuing the policy close.
    // Depending on TCP scheduling the peer observes either that close frame or a reset.
    let terminated = timeout(Duration::from_secs(1), async {
        loop {
            match busy_client.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                outcome => break outcome,
            }
        }
    })
    .await
    .expect("rate-limited connection terminates");
    assert!(matches!(
        terminated,
        Some(Ok(Message::Close(_))) | Some(Err(_)) | None
    ));
    wait_for_client_count(&stats, 0).await;

    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_rejects_invalid_handshakes_without_stopping_the_listener() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-invalid-handshake-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        RuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let mut invalid_client = TcpStream::connect(stats.listen_addr())
        .await
        .expect("connect raw tcp client");
    invalid_client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("send invalid websocket handshake");
    invalid_client
        .shutdown()
        .await
        .expect("close invalid tcp client");

    let (mut valid_client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("listener remains available after invalid handshake");
    wait_for_client_count(&stats, 1).await;
    valid_client.close(None).await.expect("close valid client");
    wait_for_client_count(&stats, 0).await;

    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_cleans_up_after_an_abrupt_websocket_disconnect() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-abrupt-disconnect-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
        },
        RuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let (client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");
    wait_for_client_count(&stats, 1).await;
    let mut stream = client.into_inner();
    stream
        .shutdown()
        .await
        .expect("close tcp stream without websocket close frame");
    wait_for_client_count(&stats, 0).await;

    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_disconnects_a_slow_client_when_the_outbound_queue_is_full() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-slow-client-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(2),
            heartbeat_interval: Duration::from_millis(1),
        },
        FloodRuntimeHandler,
        signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("runtime reports listen address")
    })
    .await
    .expect("read runtime stats");

    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .expect("connect websocket client");
    wait_for_client_count(&stats, 1).await;
    client
        .send(Message::Text(
            serde_json::json!({"route": 777_777, "data": {}})
                .to_string()
                .into(),
        ))
        .await
        .expect("ask handler to flood the outbound queue");

    wait_for_client_count(&stats, 0).await;
    drop(client);

    stop.stop();
    server
        .await
        .expect("runtime task joins")
        .expect("runtime stops");
}
