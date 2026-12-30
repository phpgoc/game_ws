use super::*;
use crate::GameSettings;
use share_type_public::GameId;
use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_tungstenite::connect_async;

struct RecursivePayload {
    dropped: Arc<AtomicUsize>,
    nested: bool,
}

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        self.dropped
            .fetch_add(if self.nested { 100 } else { 1 }, Ordering::SeqCst);
        std::panic::panic_any(Self {
            dropped: self.dropped.clone(),
            nested: true,
        });
    }
}

#[derive(Debug)]
struct DropError(Arc<AtomicUsize>);

impl fmt::Display for DropError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("private-connection-error")
    }
}
impl std::error::Error for DropError {}

impl Drop for DropError {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(RecursivePayload {
            dropped: self.0.clone(),
            nested: true,
        });
    }
}

fn contained<T>(result: std::thread::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(payload) => {
            std::mem::forget(payload);
            None
        }
    }
}

struct LeaseHealthCache(Box<dyn Fn() -> UserRoomClaimFuture<bool> + Send + Sync>);

impl UserRoomClaimCache for LeaseHealthCache {
    fn claim(
        &self,
        _: UserRoomClaim,
        _: String,
        _: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        Box::pin(async { Ok(UserRoomClaimOutcome::Inactive) })
    }

    fn release(&self, _: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }

    fn is_current_session(&self, _: i32, _: String) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }

    fn verify_server_lease(&self) -> UserRoomClaimFuture<bool> {
        (self.0)()
    }
}

struct LeaseHealthHandler;

impl GameHandler for LeaseHealthHandler {
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(crate::SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
}

async fn lease_server(
    verify: impl Fn() -> UserRoomClaimFuture<bool> + Send + Sync + 'static,
) -> (
    RuntimeStopHandle,
    RuntimeStats,
    tokio::task::JoinHandle<anyhow::Result<RuntimeStats>>,
) {
    let mut registry = GameRegistry::new();
    registry.register(LeaseHealthHandler).unwrap();
    let registry = registry
        .with_user_room_claim_cache("lease-test", Arc::new(LeaseHealthCache(Box::new(verify))));
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "lease-health-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(30),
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
    (stop, stats, runtime)
}

async fn next_lease_check() {
    tokio::time::pause();
    tokio::time::advance(OFFICIAL_ROOM_LEASE_CHECK_INTERVAL).await;
    tokio::time::resume();
}

#[tokio::test(start_paused = true)]
async fn delayed_poll_runs_one_due_check_then_keeps_the_original_cadence() {
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let cache = LeaseHealthCache(Box::new(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(true) })
    }));
    let mut monitor = Box::pin(wait_for_lease_loss(Some(&cache), "delayed-lease"));
    assert!(futures_util::poll!(&mut monitor).is_pending());
    assert_eq!(count.load(Ordering::SeqCst), 0);
    tokio::time::advance(OFFICIAL_ROOM_LEASE_CHECK_INTERVAL * 2 + Duration::from_secs(1)).await;
    assert!(futures_util::poll!(&mut monitor).is_pending());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    tokio::time::advance(OFFICIAL_ROOM_LEASE_CHECK_INTERVAL - Duration::from_secs(1)).await;
    assert!(futures_util::poll!(&mut monitor).is_pending());
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn lost_official_room_lease_disconnects_existing_connections_and_drains() {
    let (stop, stats, runtime) = lease_server(|| Box::pin(async { Ok(false) })).await;
    // 真实 TCP 握手和服务端登记期间不能自动推进虚拟时钟，否则可能先触发握手或空闲超时。
    let _client = tokio::time::timeout(Duration::from_secs(2), async {
        let (client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
            .await
            .unwrap();
        while stats.client_count().await == 0 {
            tokio::task::yield_now().await;
        }
        client
    })
    .await
    .expect("websocket registered before simulating lease loss");
    assert_eq!(stats.client_count().await, 1);

    next_lease_check().await;

    let stopped = tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .expect("lease loss must stop the runtime")
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
    assert!(TcpStream::connect(stopped.listen_addr()).await.is_err());
    drop(stop);
}

#[tokio::test]
async fn stalled_lease_check_does_not_delay_explicit_stop() {
    let started = Arc::new(tokio::sync::Notify::new());
    let checking = started.clone();
    let (stop, stats, runtime) = lease_server(move || {
        checking.notify_one();
        Box::pin(std::future::pending())
    })
    .await;
    let _client = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .unwrap();
    next_lease_check().await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .expect("stop must not wait for the lease deadline")
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}

#[tokio::test]
async fn pending_lease_check_allows_handshakes_but_still_stops_on_loss() {
    let (started, mut checks) = tokio::sync::mpsc::unbounded_channel();
    let (_stop, stats, runtime) = lease_server(move || {
        let (reply, result) = tokio::sync::oneshot::channel();
        started.send(reply).unwrap();
        Box::pin(async move { Ok(result.await.unwrap()) })
    })
    .await;
    let url = format!("ws://{}", stats.listen_addr());
    let _first = connect_async(&url).await.unwrap();
    next_lease_check().await;
    let reply = tokio::time::timeout(Duration::from_secs(2), checks.recv())
        .await
        .unwrap()
        .unwrap();
    let _second = tokio::time::timeout(Duration::from_secs(2), connect_async(&url))
        .await
        .expect("slow cache must not freeze the listener")
        .unwrap();
    assert!(checks.try_recv().is_err());
    reply
        .send(false)
        .expect("accept must not cancel or restart lease verification");
    tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .expect("lost lease stops the listener")
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}

#[tokio::test]
async fn listener_activity_does_not_extend_a_stalled_lease_deadline() {
    let started = Arc::new(tokio::sync::Notify::new());
    let checking = started.clone();
    let (_stop, stats, runtime) = lease_server(move || {
        checking.notify_one();
        Box::pin(std::future::pending())
    })
    .await;
    let url = format!("ws://{}", stats.listen_addr());
    let _first = connect_async(&url).await.unwrap();
    next_lease_check().await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(AUTHORIZATION_TIMEOUT / 2).await;
    tokio::time::resume();
    let _second = tokio::time::timeout(Duration::from_secs(2), connect_async(&url))
        .await
        .unwrap()
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(AUTHORIZATION_TIMEOUT / 2).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .expect("accept must not reset the original lease deadline")
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}

#[tokio::test]
async fn lease_callback_failures_follow_normal_connection_cleanup() {
    for panics in [false, true] {
        let (_stop, stats, runtime) = lease_server(move || {
            if panics {
                panic!("test lease callback panic");
            }
            Box::pin(async { anyhow::bail!("test lease backend unavailable") })
        })
        .await;
        let _client = connect_async(format!("ws://{}", stats.listen_addr()))
            .await
            .unwrap();
        next_lease_check().await;
        tokio::time::timeout(Duration::from_secs(2), runtime)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stats.client_count().await, 0);
        assert_eq!(stats.connection_slots.available_permits(), MAX_CONNECTIONS);
        assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
    }
}

#[tokio::test]
async fn supervision_contains_recursive_panic_and_error_destruction() {
    for panics in [false, true] {
        let dropped = Arc::new(AtomicUsize::new(0));
        let observed = dropped.clone();
        let connection = async move {
            if panics {
                std::panic::panic_any(RecursivePayload {
                    dropped: observed,
                    nested: false,
                });
            }
            Err(anyhow::Error::new(DropError(observed)))
        };
        let result = AssertUnwindSafe(supervise_connection(
            connection,
            1,
            "127.0.0.1:10000".parse().unwrap(),
        ))
        .catch_unwind()
        .await;
        assert_eq!(contained(result), Some(()));
        assert_eq!(dropped.load(Ordering::SeqCst), if panics { 1 } else { 101 });
    }
    supervise_connection(async { Ok(()) }, 2, "127.0.0.1:10001".parse().unwrap()).await;
}

#[tokio::test]
async fn connection_reaping_contains_recursive_payloads_and_handles_success_and_cancellation() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let observed = dropped.clone();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        std::panic::panic_any(RecursivePayload {
            dropped: observed,
            nested: false,
        });
    });
    tasks.spawn(async {});
    while let Some(result) = tasks.join_next().await {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| finish_connection_task(result)));
        assert_eq!(contained(result), Some(()));
    }
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    let task = tokio::spawn(std::future::pending::<()>());
    task.abort();
    let result = task.await;
    assert!(result.as_ref().unwrap_err().is_cancelled());
    finish_connection_task(result);
}
