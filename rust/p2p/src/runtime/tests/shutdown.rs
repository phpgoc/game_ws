use super::*;
use std::sync::atomic::AtomicBool;
use tokio::sync::Notify;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

#[path = "authorization.rs"]
mod authorization;
#[path = "backpressure.rs"]
mod backpressure;
#[path = "capacity.rs"]
mod capacity;
#[path = "configuration.rs"]
mod configuration;
#[path = "handshake_capacity.rs"]
mod handshake_capacity;
#[path = "ordering.rs"]
mod ordering;
#[path = "preflight.rs"]
mod preflight;
#[path = "stop_signal.rs"]
mod stop_signal;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn ice_config() -> IceServiceConfig {
    IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "shutdown-test-secret".into(),
        600,
    )
    .unwrap()
}

async fn start(
    options: P2pRuntimeOptions,
) -> (
    watch::Sender<bool>,
    P2pRuntimeStats,
    SocketAddr,
    tokio::task::JoinHandle<anyhow::Result<P2pRuntimeStats>>,
) {
    start_with_idle_timeout(options, Duration::from_secs(60)).await
}

async fn start_with_idle_timeout(
    options: P2pRuntimeOptions,
    idle_timeout: Duration,
) -> (
    watch::Sender<bool>,
    P2pRuntimeStats,
    SocketAddr,
    tokio::task::JoinHandle<anyhow::Result<P2pRuntimeStats>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, signal) = watch::channel(false);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_p2p_listener_until_stopped_with_options(
        listener,
        ice_config(),
        idle_timeout,
        Duration::from_secs(60),
        signal,
        Some(ready_tx),
        options,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    (stop, stats, address, task)
}

async fn join(client: &mut Client, name: &str) {
    client
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::JOIN as i32,
                "data": {"game": "quoridor", "room": "shutdown-room", "name": name},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
}

async fn joined(client: &mut Client) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let response: Value = serde_json::from_str(&text).unwrap();
                if response["route"] == P2pRoutes::JOIN as i32 {
                    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                    break;
                }
            }
        }
    })
    .await
    .expect("JOIN response arrives");
}

async fn closed(client: &mut Client) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(Ok(frame)) = client.next().await {
            if matches!(frame, Message::Close(_)) {
                return;
            }
        }
    })
    .await
    .expect("stopped P2P connection releases its socket");
}

#[tokio::test]
async fn heartbeats_cannot_keep_an_incomplete_message_and_its_room_alive() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };
    let idle = Duration::from_millis(500);
    let (stop, stats, address, task) =
        start_with_idle_timeout(P2pRuntimeOptions::default(), idle).await;
    let budget = stats
        .state
        .lock()
        .await
        .queue_budgets
        .inbound_transport
        .clone();
    let capacity = budget.available_permits();
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut client, "fragmented").await;
    joined(&mut client).await;
    client
        .send(Message::Frame(Frame::message(
            vec![b'x'; 8192],
            OpCode::Data(Data::Text),
            false,
        )))
        .await
        .unwrap();
    tokio::time::timeout(idle, async {
        while budget.available_permits() > capacity - 8192 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut ticks = 0;
    let mut pulse = tokio::time::interval(idle / 5);
    tokio::time::timeout(idle * 3, async {
        loop {
            tokio::select! {
                _ = pulse.tick() => {
                    ticks += 1;
                    if client.send(Message::Pong(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                frame = client.next() => if matches!(frame, None | Some(Err(_) | Ok(Message::Close(_)))) {
                    break;
                },
            }
        }
    }).await.expect("control frames must not renew a partial message");
    assert!(
        ticks >= 3,
        "ordinary fragmentation must not disconnect immediately"
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed-out peer must be removed");
    assert_eq!(stats.room_count().await, 0);
    assert_eq!(budget.available_permits(), capacity);
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn stop_removes_room_memberships_before_returning() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let (mut first, _) = connect_async(format!("ws://{address}")).await.unwrap();
    let (mut second, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    join(&mut second, "second").await;
    joined(&mut second).await;
    assert_eq!(stats.room_count().await, 1);
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(
        stopped.room_count().await,
        0,
        "stop removes P2P rooms instead of retaining stale peers"
    );
    assert!(stopped.state.lock().await.memberships.is_empty());
    closed(&mut first).await;
    closed(&mut second).await;
}

#[tokio::test]
async fn cancelling_listener_removes_memberships_with_live_stop_controller() {
    let (_stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let (mut first, _) = connect_async(format!("ws://{address}")).await.unwrap();
    let (mut second, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut first, "first").await;
    joined(&mut first).await;
    join(&mut second, "second").await;
    joined(&mut second).await;
    assert_eq!(stats.room_count().await, 1);

    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 0 || !stats.state.lock().await.memberships.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancellation must clean room memberships as well as connection tasks");
    assert_eq!(stats.room_count().await, 0);
    closed(&mut first).await;
    closed(&mut second).await;
    assert!(TcpListener::bind(address).await.is_ok());
}

struct PermissionGuard(Arc<AtomicBool>);

impl Drop for PermissionGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn stop_cancels_permission_check_and_closes_transport_tasks() {
    assert_permission_wait_stops(false).await;
}

#[tokio::test]
async fn cancelling_listener_cancels_permission_check_and_releases_capacity() {
    assert_permission_wait_stops(true).await;
}

async fn assert_permission_wait_stops(cancel: bool) {
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let started = Arc::clone(&started);
        let dropped = Arc::clone(&dropped);
        move |_| {
            let started = Arc::clone(&started);
            let guard = PermissionGuard(Arc::clone(&dropped));
            Box::pin(async move {
                let _guard = guard;
                started.notify_one();
                std::future::pending().await
            })
        }
    }));
    let (stop, stats, address, task) = start(options).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut client, "pending").await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    if cancel {
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !dropped.load(Ordering::SeqCst) || stats.client_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation drops pending permission work and returns connection capacity");
    } else {
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
    closed(&mut client).await;
}

#[tokio::test]
async fn stop_cancels_incomplete_handshake_and_releases_socket() {
    assert_handshake_stops(false).await;
}

#[tokio::test]
async fn cancelling_listener_releases_incomplete_handshake_without_waiting_for_timeout() {
    assert_handshake_stops(true).await;
}

async fn assert_handshake_stops(cancel: bool) {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let client = TcpStream::connect(address).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES - 1
    );
    if cancel {
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        tokio::time::timeout(Duration::from_secs(2), async {
            while stats.client_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation interrupts incomplete handshake and returns capacity");
    } else {
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert_eq!(stats.client_count(), 0);
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
    tokio::time::timeout(Duration::from_secs(1), client.readable())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(client.try_read(&mut [0]).unwrap(), 0);
    assert!(TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn dropping_stop_controller_drains_existing_connections() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut client, "owner").await;
    joined(&mut client).await;
    assert_eq!(stats.room_count().await, 1);
    drop(stop);
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    closed(&mut client).await;
}

#[tokio::test]
async fn lease_health_failure_forwards_shutdown_to_runtime_connections() {
    let (_external_stop, external_signal) = watch::channel(false);
    let (runtime_stop, mut runtime_signal) = watch::channel(false);
    let monitor = tokio::spawn(forward_shutdown_signal(
        external_signal,
        runtime_stop,
        async { anyhow::bail!("lease lost") },
    ));

    tokio::time::timeout(Duration::from_secs(1), wait_for_stop(&mut runtime_signal))
        .await
        .expect("lease loss must stop the runtime and its connection tasks");
    monitor.await.unwrap();
}

#[tokio::test]
async fn permission_checker_panic_disconnects_joiner_and_keeps_listener_usable() {
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new(|session| {
        Box::pin(async move {
            assert!(
                session.as_deref() != Some("panic-check"),
                "test permission panic"
            );
            true
        })
    }));
    let (stop, stats, address, task) = start(options).await;
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut peer, "peer").await;
    joined(&mut peer).await;
    first.send(Message::Text(serde_json::json!({
        "route": P2pRoutes::JOIN as i32,
        "data": {"game": "quoridor", "room": "shutdown-room", "name": "first", "session_id": "panic-check"},
    }).to_string().into())).await.unwrap();
    closed(&mut first).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(stats.state.lock().await.memberships.len(), 1);
    assert!(!task.is_finished());
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "replacement").await;
    joined(&mut replacement).await;
    assert_eq!(stats.state.lock().await.memberships.len(), 2);
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    closed(&mut peer).await;
    closed(&mut replacement).await;
}
