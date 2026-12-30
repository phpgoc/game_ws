use super::*;
use futures_util::{SinkExt, StreamExt};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::sync::Notify;
use tokio_tungstenite::connect_async;

#[path = "lock_cancellation/completion.rs"]
mod completion;

struct LockHandler {
    normalized: Arc<Notify>,
    notify_route: i32,
    handled: Arc<AtomicUsize>,
}

impl GameHandler for LockHandler {
    fn normalize_common_request(&self, request: &mut ClientRequest) {
        if request.route == self.notify_route {
            self.normalized.notify_one();
        }
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn build_game_state(&self) -> Box<dyn crate::GameState> {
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
        self.handled.fetch_add(1, Ordering::SeqCst);
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

#[derive(Clone, Copy)]
enum EndConnection {
    PeerClose,
    OutboundOverflow,
    InboundOverflow,
    Stop,
    Complete,
}

#[tokio::test]
async fn unregistered_close_returns_connection_slot_before_room_unlocks() {
    use crate::runtime::{
        GameRegistry, MAX_CONNECTIONS, run_multi_game_runtime_until_stopped_with_ready,
    };
    let notified = Arc::new(Notify::new());
    let mut registry = GameRegistry::new();
    let join = share_type_public::Routes::JOIN as i32;
    registry
        .register(LockHandler {
            normalized: notified.clone(),
            notify_route: join,
            handled: Arc::new(AtomicUsize::new(0)),
        })
        .unwrap();
    let room = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "unregistered-close",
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
    let _reserved = stats
        .connection_slots
        .try_acquire_many((MAX_CONNECTIONS - 1) as u32)
        .unwrap();
    let locked = room.lock().await;
    let url = format!("ws://{}", stats.listen_addr());
    let (mut client, _) = connect_async(&url).await.unwrap();
    client
        .send(Message::Text(
            serde_json::json!({
                "route": join,
                "data": {"name": "first", "password": "locked", "game_id": GameId::LANDLORD as i32},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), notified.notified())
        .await
        .unwrap();
    client.close(None).await.unwrap();
    let slot = tokio::time::timeout(Duration::from_secs(2), stats.connection_slots.acquire())
        .await
        .expect("a cancelled JOIN has no registered session to clean up")
        .unwrap();
    drop(slot);
    let (mut next, _) = connect_async(&url).await.unwrap();
    next.close(None).await.unwrap();
    drop(locked);
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn peer_close_cancels_a_request_waiting_for_the_room_lock() {
    check_waiting_request(EndConnection::PeerClose).await;
}

#[tokio::test]
async fn outbound_overflow_cancels_a_request_waiting_for_the_room_lock() {
    check_waiting_request(EndConnection::OutboundOverflow).await;
}

#[tokio::test]
async fn inbound_overflow_cancels_a_request_waiting_for_the_room_lock() {
    check_waiting_request(EndConnection::InboundOverflow).await;
}

#[tokio::test]
async fn stop_cancels_a_request_waiting_for_the_room_lock() {
    check_waiting_request(EndConnection::Stop).await;
}

#[tokio::test]
async fn a_live_connection_executes_the_request_after_the_room_is_unlocked() {
    check_waiting_request(EndConnection::Complete).await;
}

#[tokio::test]
async fn disconnect_releases_the_room_while_waiting_for_the_handler() {
    check_handler_wait_releases_room(false).await;
}

#[tokio::test]
async fn stop_releases_the_room_while_waiting_for_the_handler() {
    check_handler_wait_releases_room(true).await;
}

async fn check_handler_wait_releases_room(stopping: bool) {
    let room = Mutex::new(());
    let handler = Mutex::new(());
    let locked_handler = handler.lock().await;
    let (stop, mut signal) = runtime_stop_channel();
    let (disconnect, mut disconnected) = tokio::sync::watch::channel(false);
    let waiting = super::super::lifecycle::while_connected(
        async {
            let room = room.lock().await;
            let handler = handler.lock().await;
            (room, handler)
        },
        &mut signal,
        &mut disconnected,
    );
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert!(
        room.try_lock().is_err(),
        "request owns the room while waiting"
    );
    if stopping {
        stop.stop();
    } else {
        disconnect.send(true).unwrap();
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut waiting)
            .await
            .expect("cancellation does not wait for the handler")
            .is_none()
    );
    assert!(room.try_lock().is_ok(), "cancellation releases the room");
    drop(locked_handler);
}

async fn check_waiting_request(end: EndConnection) {
    let normalized = Arc::new(Notify::new());
    let handled = Arc::new(AtomicUsize::new(0));
    let mut registry = super::super::GameRegistry::new();
    registry
        .register(LockHandler {
            normalized: Arc::clone(&normalized),
            notify_route: 5901,
            handled: Arc::clone(&handled),
        })
        .unwrap();
    let room = Arc::clone(&registry.first_slot().unwrap().room_service);
    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    // Run the listener with this exact stop signal so stop is observable before
    // releasing the lock, without relying on scheduling delays.
    let server = tokio::spawn(super::super::run_game_registry_runtime(
        RuntimeConfig {
            service_name: "waiting-request-cancellation",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(10),
            heartbeat_interval: Duration::from_secs(30),
        },
        registry,
        signal.clone(),
        signal,
        Some(ready_tx),
        None,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .unwrap();
    client.send(Message::Text(serde_json::json!({
        "route": share_type_public::Routes::JOIN as i32,
        "data": {"name": "owner", "password": "waiting-room", "game_id": GameId::LANDLORD as i32},
    }).to_string().into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["route"] == share_type_public::Routes::JOIN as i32 {
                    assert_eq!(value["code"], WsResponseCode::JOINED as i32);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    let locked = room.lock().await;
    let sender = stats.senders.lock().await.values().next().unwrap().clone();
    let mut disconnected = sender.disconnect.subscribe();
    let request = Message::Text(
        serde_json::json!({
            "route": 5901, "data": {},
        })
        .to_string()
        .into(),
    );
    client.send(request.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), normalized.notified())
        .await
        .unwrap();
    match end {
        EndConnection::PeerClose => client.close(None).await.unwrap(),
        EndConnection::OutboundOverflow => {
            assert_eq!(
                sender.send(Message::Text(
                    "x".repeat(super::super::MAX_OUTBOUND_BYTES + 1).into()
                )),
                Err(SessionSendError::Full),
            );
        }
        EndConnection::InboundOverflow => {
            for _ in 0..=super::super::INBOUND_QUEUE_CAPACITY {
                if client.send(request.clone()).await.is_err() {
                    break;
                }
            }
        }
        EndConnection::Stop => stop.stop(),
        EndConnection::Complete => {}
    }
    if !matches!(end, EndConnection::Stop | EndConnection::Complete) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !*disconnected.borrow_and_update() {
                disconnected.changed().await.unwrap();
            }
        })
        .await
        .expect("connection cancellation is recorded before unlocking");
    }
    drop(locked);
    if matches!(end, EndConnection::Complete) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["route"] == 5901 {
                        assert_eq!(value["code"], WsResponseCode::OK as i32);
                        break;
                    }
                }
            }
        })
        .await
        .expect("a live connection receives its response");
        client.close(None).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled connection unregisters");
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        handled.load(Ordering::SeqCst),
        usize::from(matches!(end, EndConnection::Complete)),
        "only a live connection may execute its pending request",
    );
    assert!(
        room.lock()
            .await
            .connected_session_ids("waiting-room")
            .is_empty()
    );
}
