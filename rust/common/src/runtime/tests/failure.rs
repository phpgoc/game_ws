use super::*;
use crate::runtime::{ConnectionContext, GameRegistry, handle_connection};
use futures_util::{FutureExt, SinkExt, StreamExt};
use std::{panic::AssertUnwindSafe, time::Duration};
use tokio::sync::Semaphore;
use tokio_tungstenite::connect_async;

#[path = "failure/official_creation.rs"]
mod official_creation;

#[path = "failure/disconnect.rs"]
mod disconnect;

#[path = "failure/departure.rs"]
mod departure;

#[path = "failure/lifecycle_payload.rs"]
mod lifecycle_payload;

#[path = "failure/connection_payload.rs"]
mod connection_payload;

#[path = "failure/committed_dispatch.rs"]
mod committed_dispatch;

#[path = "failure/common_hook_mutation.rs"]
mod common_hook_mutation;

#[path = "failure/join_mutation.rs"]
mod join_mutation;

#[path = "failure/initialization.rs"]
mod initialization;

#[path = "failure/game_request.rs"]
mod game_request;

#[path = "failure/common_mutation.rs"]
mod common_mutation;

#[path = "failure/ai_allocation.rs"]
mod ai_allocation;

struct PanickingHandler {
    during_join: bool,
}

impl GameHandler for PanickingHandler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn after_common_request(
        &mut self,
        _room: &mut RoomService,
        _session: SessionId,
        _request: &ClientRequest,
        _dispatch: &mut Dispatch,
    ) {
        if std::mem::take(&mut self.during_join) {
            panic!("test panic before provisional JOIN is bound");
        }
    }

    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        if request.route == 5901 {
            panic!("test panic after successful JOIN");
        }
        room.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE)
    }
}

#[tokio::test]
async fn handler_panic_disconnects_bound_session_and_stops_transport_tasks() {
    assert_panic_cleans_connection(false).await;
}

#[tokio::test]
async fn join_hook_panic_disconnects_provisional_session_and_stops_transport_tasks() {
    assert_panic_cleans_connection(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_accepts_rejoin_and_other_clients_after_handler_panic() {
    assert_listener_survives_panic(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_accepts_rejoin_and_other_clients_after_join_hook_panic() {
    assert_listener_survives_panic(true).await;
}

async fn request(
    client: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    route: i32,
    data: Value,
) -> Value {
    client
        .send(Message::Text(
            serde_json::json!({"route": route, "data": data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let response: Value = serde_json::from_str(&text).unwrap();
                if response["route"] == route {
                    return response;
                }
            }
        }
    })
    .await
    .expect("listener must keep serving requests after a connection panic")
}

async fn assert_listener_survives_panic(during_join: bool) {
    let mut registry = GameRegistry::new();
    registry.register(PanickingHandler { during_join }).unwrap();
    let room = Arc::clone(&registry.first_slot().unwrap().room_service);
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "panic-recovery-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        registry,
        signal,
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let join_route = share_type_public::Routes::JOIN as i32;
    let owner = serde_json::json!({
        "name": "owner", "password": "panic-room", "game_id": GameId::LANDLORD as i32,
    });
    let (mut affected, _) = connect_async(&url).await.unwrap();
    if during_join {
        affected
            .send(Message::Text(
                serde_json::json!({"route": join_route, "data": owner})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    } else {
        request(&mut affected, join_route, owner.clone()).await;
        affected
            .send(Message::Text(
                serde_json::json!({"route": 5901, "data": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let disconnected = {
                let service = room.lock().await;
                !service.room_exists("panic-room")
                    && service.connected_session_ids("panic-room").is_empty()
            };
            if disconnected && stats.client_count().await == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("panic must unregister transport and room sessions");
    assert!(
        !server.is_finished(),
        "one panic must not stop the listener"
    );

    let (mut rejoined, _) = connect_async(&url).await.unwrap();
    let response = request(&mut rejoined, join_route, owner).await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    {
        let service = room.lock().await;
        let common = service.room_common_state("panic-room").unwrap();
        assert!(!common.lock().unwrap().is_disconnected(0));
        assert_eq!(service.connected_session_ids("panic-room").len(), 1);
    }
    let (mut other, _) = connect_async(&url).await.unwrap();
    let response = request(
        &mut other,
        join_route,
        serde_json::json!({
            "name": "other", "password": "other-room", "game_id": GameId::LANDLORD as i32,
        }),
    )
    .await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    for client in [&mut rejoined, &mut other] {
        let response = request(client, 5902, serde_json::json!({})).await;
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    }
    rejoined.close(None).await.unwrap();
    other.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("healthy clients clean up after closing");
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

async fn assert_panic_cleans_connection(during_join: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut registry = GameRegistry::new();
    registry.register(PanickingHandler { during_join }).unwrap();
    let room = Arc::clone(&registry.first_slot().unwrap().room_service);
    let registry = Arc::new(registry);
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let slots = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&slots).acquire_owned().await.unwrap();
    let (_stop, signal) = runtime_stop_channel();
    let context = ConnectionContext {
        idle_timeout: Duration::from_secs(60),
        heartbeat_interval: Duration::from_secs(60),
        senders: Arc::clone(&senders),
        registry,
        stop_signal: signal,
        connection_permit: permit,
        handshake_permit: super::test_handshake_permit(),
    };
    let server = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        AssertUnwindSafe(handle_connection(stream, peer, 1, context))
            .catch_unwind()
            .await
    });
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    client.send(Message::Text(serde_json::json!({
        "route": share_type_public::Routes::JOIN as i32,
        "data": {"name": "owner", "password": "panic-room", "game_id": GameId::LANDLORD as i32}
    }).to_string().into())).await.unwrap();
    if !during_join {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["route"] == share_type_public::Routes::JOIN as i32 {
                        break;
                    }
                }
            }
        })
        .await
        .expect("initial JOIN succeeds");
        client
            .send(Message::Text(
                serde_json::json!({"route": 5901, "data": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("panic must finish the connection")
            .unwrap()
            .is_err()
    );
    assert!(
        senders.lock().await.is_empty(),
        "panic must unregister the session sender"
    );
    assert_eq!(
        slots.available_permits(),
        1,
        "panic releases connection capacity"
    );
    let room = room.lock().await;
    assert!(
        room.connected_session_ids("panic-room").is_empty(),
        "panic disconnects the room member"
    );
    assert!(
        !room.room_exists("panic-room"),
        "failed game request or JOIN hook must retire its room"
    );
    drop(room);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            match client.next().await {
                Some(Ok(Message::Ping(_))) => {}
                Some(Ok(Message::Text(_))) => {}
                _ => break,
            }
        }
    })
    .await
    .expect("panicking connection must close its socket");
}
