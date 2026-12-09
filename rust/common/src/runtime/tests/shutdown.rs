use super::*;
use crate::runtime::{
    ConnectionContext, GameRegistry, JoinAuthorizationFuture, OfficialStartIdentity,
    StartAuthorizationFuture, handle_connection,
};
use futures_util::{SinkExt, StreamExt};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, Semaphore},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct PendingAuthorizationHandler {
    pending_join: bool,
    started: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

struct AuthorizationGuard(Arc<AtomicBool>);

impl Drop for AuthorizationGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl PendingAuthorizationHandler {
    fn pending_authorization<T: Send + 'static>(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>> {
        let started = Arc::clone(&self.started);
        let guard = AuthorizationGuard(Arc::clone(&self.dropped));
        Box::pin(async move {
            let _guard = guard;
            started.notify_one();
            std::future::pending().await
        })
    }
}

impl GameHandler for PendingAuthorizationHandler {
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::DOMINOES
    }

    fn authorize_join(&self, _: &WsJoinRequest) -> JoinAuthorizationFuture {
        if self.pending_join {
            self.pending_authorization()
        } else {
            Box::pin(async {
                JoinAuthorization {
                    user_id: Some(1),
                    has_active_membership: true,
                    ..JoinAuthorization::ALLOW_NONMEMBER
                }
            })
        }
    }

    fn requires_start_membership_refresh(&self) -> bool {
        true
    }

    fn refresh_start_membership(&self, _: OfficialStartIdentity) -> StartAuthorizationFuture {
        self.pending_authorization()
    }

    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        panic!("shutdown must cancel authorization before game request dispatch");
    }
}

async fn send(client: &mut Client, route: i32, data: Value) {
    client
        .send(Message::Text(
            serde_json::json!({"route": route, "data": data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
}

async fn wait_for_response(client: &mut Client, route: i32) -> Value {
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
    .expect("response before deadline")
}

async fn wait_for_socket_close(client: &mut Client) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(Ok(frame)) = client.next().await {
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await
    .expect("shutdown closes websocket");
}

#[tokio::test]
async fn stop_during_incomplete_handshake_releases_socket_and_connection_permit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, peer) = listener.accept().await.unwrap();
    let mut registry = GameRegistry::new();
    registry.register(DefaultHookHandler).unwrap();
    let slots = Arc::new(Semaphore::new(1));
    let handshake_slots = Arc::new(Semaphore::new(1));
    let (stop, signal) = runtime_stop_channel();
    let mut connection = tokio::spawn(handle_connection(
        stream,
        peer,
        1,
        ConnectionContext {
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
            senders: Arc::new(Mutex::new(HashMap::new())),
            registry: Arc::new(registry),
            stop_signal: signal,
            connection_permit: Arc::clone(&slots).acquire_owned().await.unwrap(),
            handshake_permit: Arc::clone(&handshake_slots).try_acquire_owned().unwrap(),
        },
    ));
    tokio::task::yield_now().await;
    stop.stop();
    let result = tokio::time::timeout(Duration::from_millis(500), &mut connection).await;
    if result.is_err() {
        connection.abort();
        let _ = connection.await;
    }
    result
        .expect("stop must not wait for the 10-second handshake timeout")
        .unwrap()
        .unwrap();
    assert_eq!(slots.available_permits(), 1);
    assert_eq!(handshake_slots.available_permits(), 1);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), client.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_pending_join_authorization_and_drains_connection() {
    assert_stop_cancels_authorization(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_pending_start_authorization_and_disconnects_room_member() {
    assert_stop_cancels_authorization(false, false).await;
}

#[tokio::test]
async fn cancelling_multi_game_runtime_cancels_pending_join_authorization() {
    assert_stop_cancels_authorization(true, true).await;
}

#[tokio::test]
async fn cancelling_multi_game_runtime_cleans_member_waiting_for_start_authorization() {
    assert_stop_cancels_authorization(false, true).await;
}

#[tokio::test]
async fn stalled_join_authorization_times_out_without_creating_a_room() {
    assert_authorization_timeout_cleans_connection(
        true,
        Duration::from_millis(100),
        Duration::from_secs(1),
    )
    .await;
}

#[tokio::test]
async fn stalled_start_authorization_times_out_and_disconnects_room_member() {
    assert_authorization_timeout_cleans_connection(
        false,
        Duration::from_millis(100),
        Duration::from_secs(1),
    )
    .await;
}

#[tokio::test]
async fn peer_close_cancels_pending_join_authorization() {
    assert_peer_disconnect_cancels_authorization(true, false).await;
}

#[tokio::test]
async fn peer_close_cancels_pending_start_authorization() {
    assert_peer_disconnect_cancels_authorization(false, false).await;
}

#[tokio::test]
async fn abrupt_disconnect_cancels_pending_join_authorization() {
    assert_peer_disconnect_cancels_authorization(true, true).await;
}

#[tokio::test]
async fn abrupt_disconnect_cancels_pending_start_authorization() {
    assert_peer_disconnect_cancels_authorization(false, true).await;
}

async fn assert_peer_disconnect_cancels_authorization(pending_join: bool, abrupt: bool) {
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let mut registry = GameRegistry::new();
    registry
        .register(PendingAuthorizationHandler {
            pending_join,
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        })
        .unwrap();
    let room = Arc::clone(&registry.first_slot().unwrap().room_service);
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let slots = Arc::new(Semaphore::new(1));
    let (_stop, signal) = runtime_stop_channel();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let context = ConnectionContext {
        idle_timeout: Duration::from_secs(60),
        heartbeat_interval: Duration::from_secs(60),
        senders: Arc::clone(&senders),
        registry: Arc::new(registry),
        stop_signal: signal,
        connection_permit: Arc::clone(&slots).acquire_owned().await.unwrap(),
        handshake_permit: super::test_handshake_permit(),
    };
    let mut connection = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        handle_connection(stream, peer, 1, context).await
    });
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    let join = share_type_public::Routes::JOIN as i32;
    send(
        &mut client,
        join,
        serde_json::json!({
            "name": "owner", "password": "disconnected-room",
            "game_id": GameId::DOMINOES as i32, "session_id": "owner-token",
        }),
    )
    .await;
    if !pending_join {
        assert_eq!(
            wait_for_response(&mut client, join).await["code"],
            WsResponseCode::JOINED as i32
        );
        send(
            &mut client,
            share_type_public::Routes::START as i32,
            serde_json::json!({}),
        )
        .await;
    }
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("authorization started");
    // 鉴权尚未完成时追加请求，断线后也不能再执行这些排队请求。
    send(&mut client, 5901, serde_json::json!({})).await;
    if !abrupt {
        client.close(None).await.unwrap();
    }
    drop(client);
    let result = tokio::time::timeout(Duration::from_secs(1), &mut connection).await;
    if result.is_err() {
        connection.abort();
        let _ = connection.await;
    }
    result
        .expect("peer disconnect must cancel authorization before its ten-second deadline")
        .unwrap()
        .unwrap();
    assert!(
        dropped.load(Ordering::SeqCst),
        "disconnect drops pending authorization"
    );
    assert!(senders.lock().await.is_empty());
    assert_eq!(slots.available_permits(), 1);
    let service = room.lock().await;
    assert!(
        service
            .connected_session_ids("disconnected-room")
            .is_empty()
    );
    if pending_join {
        assert!(
            !service.room_exists("disconnected-room"),
            "closed client must not create a room"
        );
    } else {
        let common = service.room_common_state("disconnected-room").unwrap();
        assert!(common.lock().unwrap().is_disconnected(0));
    }
}

#[tokio::test]
async fn authorization_deadline_is_capped_at_ten_seconds_with_a_long_idle_timeout() {
    let started = tokio::time::Instant::now();
    tokio::join!(
        assert_authorization_timeout_cleans_connection(
            true,
            Duration::from_secs(60),
            Duration::from_secs(12)
        ),
        assert_authorization_timeout_cleans_connection(
            false,
            Duration::from_secs(60),
            Duration::from_secs(12)
        ),
    );
    assert!(
        started.elapsed() >= Duration::from_secs(9),
        "the normal authorization deadline must not inherit the short test deadline"
    );
}

async fn assert_authorization_timeout_cleans_connection(
    pending_join: bool,
    idle_timeout: Duration,
    deadline: Duration,
) {
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let mut registry = GameRegistry::new();
    registry
        .register(PendingAuthorizationHandler {
            pending_join,
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        })
        .unwrap();
    let room = Arc::clone(&registry.first_slot().unwrap().room_service);
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let slots = Arc::new(Semaphore::new(1));
    let (_stop, signal) = runtime_stop_channel();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let context = ConnectionContext {
        idle_timeout,
        heartbeat_interval: Duration::from_secs(60),
        senders: Arc::clone(&senders),
        registry: Arc::new(registry),
        stop_signal: signal,
        connection_permit: Arc::clone(&slots).acquire_owned().await.unwrap(),
        handshake_permit: super::test_handshake_permit(),
    };
    let mut connection = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        handle_connection(stream, peer, 1, context).await
    });
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    let join = share_type_public::Routes::JOIN as i32;
    send(
        &mut client,
        join,
        serde_json::json!({
            "name": "owner", "password": "timeout-room",
            "game_id": GameId::DOMINOES as i32, "session_id": "owner-token",
        }),
    )
    .await;
    if !pending_join {
        assert_eq!(
            wait_for_response(&mut client, join).await["code"],
            WsResponseCode::JOINED as i32
        );
        send(
            &mut client,
            share_type_public::Routes::START as i32,
            serde_json::json!({}),
        )
        .await;
    }
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("authorization started");
    // 保持传输活跃，确保这里测到的是鉴权截止时间而非读取侧空闲超时。
    let result = tokio::select! {
        biased;
        result = tokio::time::timeout(deadline, &mut connection) => result,
        _ = async {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if client.send(Message::Ping(Vec::new().into())).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        } => unreachable!(),
    };
    if result.is_err() {
        connection.abort();
        let _ = connection.await;
    }
    let error = result
        .expect("stalled authorization must have a deadline without a stop signal")
        .unwrap()
        .expect_err("authorization timeout closes the connection with a transport error");
    assert!(
        error.to_string().contains("authorization timed out"),
        "{error:#}"
    );
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(slots.available_permits(), 1);
    assert!(senders.lock().await.is_empty());
    let service = room.lock().await;
    assert!(service.connected_session_ids("timeout-room").is_empty());
    if pending_join {
        assert!(!service.room_exists("timeout-room"));
    } else {
        let common = service.room_common_state("timeout-room").unwrap();
        assert!(common.lock().unwrap().is_disconnected(0));
    }
    drop(service);
    wait_for_socket_close(&mut client).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_stop_waits_for_all_connected_members_and_incomplete_handshakes() {
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "shutdown-clients-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        DefaultHookHandler,
        signal,
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let join = share_type_public::Routes::JOIN as i32;
    let mut clients = Vec::new();
    for position in 0..4 {
        let (mut client, _) = connect_async(&url).await.unwrap();
        send(
            &mut client,
            join,
            serde_json::json!({
                "name": format!("member-{position}"), "password": "shutdown-room",
                "game_id": GameId::LANDLORD as i32,
            }),
        )
        .await;
        assert_eq!(
            wait_for_response(&mut client, join).await["code"],
            WsResponseCode::JOINED as i32
        );
        clients.push(client);
    }
    assert_eq!(stats.client_count().await, 4);
    let mut incomplete = TcpStream::connect(stats.listen_addr()).await.unwrap();
    incomplete
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    stop.stop();
    let stopped = tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .expect("stop drains clients without waiting for handshake or idle deadlines")
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
    assert_eq!(
        stopped.room_count().await,
        1,
        "stop preserves reconnect grace"
    );
    let service = stopped.room_services[0].lock().await;
    assert!(service.connected_session_ids("shutdown-room").is_empty());
    let common = service.room_common_state("shutdown-room").unwrap();
    for position in 0..4 {
        assert!(common.lock().unwrap().is_disconnected(position));
    }
    drop(service);
    for client in &mut clients {
        wait_for_socket_close(client).await;
    }
    let read = tokio::time::timeout(Duration::from_secs(1), incomplete.read(&mut [0]))
        .await
        .expect("stop closes incomplete handshake socket");
    assert!(matches!(read, Ok(0)) || read.is_err());
}

#[tokio::test]
async fn false_stop_update_keeps_listener_and_existing_room_usable() {
    let (stop, receiver) = watch::channel(false);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "false-stop-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        DefaultHookHandler,
        crate::runtime::StopSignal::new(receiver),
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let join = share_type_public::Routes::JOIN as i32;
    let (mut owner, _) = connect_async(&url).await.unwrap();
    send(
        &mut owner,
        join,
        serde_json::json!({
            "name": "owner", "password": "false-stop-room",
            "game_id": GameId::LANDLORD as i32,
        }),
    )
    .await;
    assert_eq!(
        wait_for_response(&mut owner, join).await["code"],
        WsResponseCode::JOINED as i32
    );
    stop.send(false).unwrap();
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    assert!(!runtime.is_finished(), "false must not stop the runtime");
    assert_eq!(stats.client_count().await, 1);
    assert_eq!(stats.room_count().await, 1);
    let (mut peer, _) = connect_async(&url).await.unwrap();
    send(
        &mut peer,
        join,
        serde_json::json!({
            "name": "peer", "password": "false-stop-room",
            "game_id": GameId::LANDLORD as i32,
        }),
    )
    .await;
    assert_eq!(
        wait_for_response(&mut peer, join).await["code"],
        WsResponseCode::JOINED as i32
    );
    assert_eq!(stats.client_count().await, 2);
    assert_eq!(stats.room_count().await, 1);
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
    assert!(
        stopped.room_services[0]
            .lock()
            .await
            .connected_session_ids("false-stop-room")
            .is_empty()
    );
    wait_for_socket_close(&mut owner).await;
    wait_for_socket_close(&mut peer).await;
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}

#[tokio::test]
async fn cancelling_runtime_cleans_registered_sessions_even_with_live_stop_handle() {
    assert_runtime_disconnects_members(true).await;
}

#[tokio::test]
async fn closing_stop_controller_cleans_registered_sessions_before_returning() {
    assert_runtime_disconnects_members(false).await;
}

async fn assert_runtime_disconnects_members(cancel: bool) {
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "cancel-runtime-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        DefaultHookHandler,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let (mut owner, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .unwrap();
    let join = share_type_public::Routes::JOIN as i32;
    send(
        &mut owner,
        join,
        serde_json::json!({
            "name": "owner", "password": "cancel-room", "game_id": GameId::LANDLORD as i32,
        }),
    )
    .await;
    assert_eq!(
        wait_for_response(&mut owner, join).await["code"],
        WsResponseCode::JOINED as i32
    );
    assert_eq!(stats.client_count().await, 1);

    if cancel {
        runtime.abort();
        assert!(matches!(runtime.await, Err(error) if error.is_cancelled()));
    } else {
        drop(stop);
        tokio::time::timeout(Duration::from_secs(2), runtime)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if stats.client_count().await == 0
                && stats.room_services[0]
                    .lock()
                    .await
                    .connected_session_ids("cancel-room")
                    .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelling the runtime must still disconnect registered members");
    let common = stats.room_services[0]
        .lock()
        .await
        .room_common_state("cancel-room")
        .unwrap();
    assert!(common.lock().unwrap().is_disconnected(0));
    wait_for_socket_close(&mut owner).await;
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}

async fn assert_stop_cancels_authorization(pending_join: bool, cancel_runtime: bool) {
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let mut registry = GameRegistry::new();
    registry
        .register(PendingAuthorizationHandler {
            pending_join,
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        })
        .unwrap();
    let room = Arc::clone(&registry.first_slot().unwrap().room_service);
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "shutdown-authorization-test",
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
    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .unwrap();
    let join = share_type_public::Routes::JOIN as i32;
    send(&mut client, join, serde_json::json!({
        "name": "owner", "password": "shutdown-room", "game_id": GameId::DOMINOES as i32, "session_id": "owner-token",
    })).await;
    if !pending_join {
        assert_eq!(
            wait_for_response(&mut client, join).await["code"],
            WsResponseCode::JOINED as i32
        );
        send(
            &mut client,
            share_type_public::Routes::START as i32,
            serde_json::json!({}),
        )
        .await;
    }
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("authorization started");
    if cancel_runtime {
        runtime.abort();
        assert!(matches!(runtime.await, Err(error) if error.is_cancelled()));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !dropped.load(Ordering::SeqCst) || stats.client_count().await != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation must stop authorization and unregister senders");
    } else {
        stop.stop();
        tokio::time::timeout(Duration::from_secs(1), runtime)
            .await
            .expect("runtime stops without waiting for authorization")
            .unwrap()
            .unwrap();
    }
    assert!(
        dropped.load(Ordering::SeqCst),
        "runtime return must wait for pending authorization cancellation"
    );
    assert_eq!(stats.client_count().await, 0);
    tokio::time::timeout(Duration::from_secs(1), async {
        while !room
            .lock()
            .await
            .connected_session_ids("shutdown-room")
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runtime finishes disconnecting the room member");
    let service = room.lock().await;
    assert!(service.connected_session_ids("shutdown-room").is_empty());
    if pending_join {
        assert!(!service.room_exists("shutdown-room"));
    } else {
        let common = service.room_common_state("shutdown-room").unwrap();
        assert!(common.lock().unwrap().is_disconnected(0));
    }
    drop(service);
    wait_for_socket_close(&mut client).await;
    assert!(
        TcpStream::connect(stats.listen_addr()).await.is_err(),
        "stopped listener no longer accepts connections"
    );
}
