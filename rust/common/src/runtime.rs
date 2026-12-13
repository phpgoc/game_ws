use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::SyncSender,
    },
    time::{Duration, Instant},
};

use futures_util::{FutureExt, StreamExt};
#[cfg(test)]
use tokio::net::TcpStream;
use tokio::{
    net::TcpListener,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinSet,
};
use tokio_tungstenite::{
    accept_async_with_config,
    tungstenite::{
        Message,
        protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode},
    },
};
use tracing::{debug, error, warn};

use crate::{
    ClientRequest, Dispatch, OfficialStartIdentity, OutboundPayload, RequestResponse, RoomService,
    SessionId, SettingsBuilderResult, from_message, room::RoomCleanupToken,
};

const MAX_CONNECTIONS: usize = 4_096;
const MAX_CONCURRENT_HANDSHAKES: usize = 256;
const MAX_CONCURRENT_AUTHORIZATIONS: usize = 64;
const OUTBOUND_QUEUE_CAPACITY: usize = 256;
const MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;
const INBOUND_QUEUE_CAPACITY: usize = 32;
const WEBSOCKET_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(10);
const INBOUND_MESSAGES_PER_SECOND: f64 = 30.0;
const INBOUND_MESSAGE_BURST: f64 = 60.0;
const LAST_HUMAN_DISCONNECT_GRACE: Duration = Duration::from_secs(30);
const ACCEPT_RETRY_MIN_DELAY: Duration = Duration::from_millis(100);
const ACCEPT_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

mod accept_retry;
mod authorization;
mod delivery;
mod diagnostics;
mod heartbeat;
mod inbound_queue;
mod lifecycle;
mod listener;
mod listener_events;
mod message_queue;
mod outbound;
mod shutdown;
mod transport;
mod user_room_claim;
pub use delivery::deliver_dispatch;
use delivery::deliver_dispatch as deliver;
pub use listener::GameRegistryListener;
use outbound::write_messages;
pub use shutdown::RuntimeShutdownSignal;

mod connection;
mod handler;
#[cfg(test)]
#[path = "runtime/tests/heartbeat_timing.rs"]
mod heartbeat_timing_tests;
mod registry;
mod server;

use connection::{ConnectionContext, handle_connection};
#[cfg(test)]
use connection::{
    MessageRateLimiter, accept_websocket_with_timeout, annotate_request_id, request_id_from_data,
};
pub use handler::{
    GameHandler, JoinAuthorization, JoinAuthorizationFuture, StartAuthorizationFuture,
};
pub use registry::GameRegistry;
#[cfg(test)]
use server::run_game_registry_runtime;
use server::run_game_registry_runtime_until_stopped_inner;
pub use server::{
    run_game_registry_server_with_cli, run_game_registry_server_with_cli_until_stopped,
    run_multi_game_runtime, run_multi_game_runtime_until_stopped,
    run_multi_game_runtime_until_stopped_with_ready, run_room_runtime,
    run_room_runtime_until_stopped, run_room_runtime_until_stopped_with_ready,
};
pub(crate) use user_room_claim::UserRoomClaimReservation;
pub use user_room_claim::{
    UserRoomClaim, UserRoomClaimCache, UserRoomClaimFuture, UserRoomClaimOutcome,
};

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub service_name: &'static str,
    pub listen_addr: String,
    /// Connection idle timeout. Must be positive and fit the monotonic clock.
    pub idle_timeout: Duration,
    /// Requested heartbeat interval. The runtime caps it at half of idle_timeout.
    pub heartbeat_interval: Duration,
}

impl RuntimeConfig {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.idle_timeout.is_zero(),
            "websocket idle_timeout must be greater than zero"
        );
        anyhow::ensure!(
            !(self.idle_timeout / 2).is_zero(),
            "websocket idle_timeout is too short for a positive heartbeat interval"
        );
        anyhow::ensure!(
            !self.heartbeat_interval.is_zero(),
            "websocket heartbeat_interval must be greater than zero"
        );
        let now = tokio::time::Instant::now();
        anyhow::ensure!(
            now.checked_add(self.idle_timeout).is_some(),
            "websocket idle_timeout exceeds the monotonic clock range"
        );
        anyhow::ensure!(
            now.checked_add(self.heartbeat_interval).is_some(),
            "websocket heartbeat_interval exceeds the monotonic clock range"
        );
        Ok(())
    }
}

fn default_heartbeat_interval(idle_timeout: Duration) -> Duration {
    Duration::from_secs(20).min(idle_timeout / 2)
}

fn effective_heartbeat_interval(requested: Duration, idle_timeout: Duration) -> Duration {
    requested.min(idle_timeout / 2)
}

#[derive(Clone)]
pub struct RuntimeStats {
    room_services: Vec<Arc<Mutex<RoomService>>>,
    senders: SessionSenders,
    listen_addr: SocketAddr,
    #[cfg(test)]
    connection_slots: Arc<Semaphore>,
    #[cfg(test)]
    handshake_slots: Arc<Semaphore>,
}

pub struct RuntimeStopHandle {
    tx: watch::Sender<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSendError {
    Full,
    Closed,
}

#[derive(Clone)]
pub struct SessionSender {
    tx: SessionQueue,
    disconnect: watch::Sender<bool>,
}

#[derive(Clone)]
enum SessionQueue {
    Direct(mpsc::Sender<Message>),
    Budgeted(message_queue::Sender),
}

impl SessionSender {
    /// 用有界发送通道和断开通知通道创建单个会话的发送器。
    /// 此适配器使用调用者的消息队列；实际网络连接另有包含在途消息的字节预算。
    pub fn new(tx: mpsc::Sender<Message>, disconnect: watch::Sender<bool>) -> Self {
        Self {
            tx: SessionQueue::Direct(tx),
            disconnect,
        }
    }

    /// 尝试将帧写入会话发送队列；队列满或网络连接字节预算超限时通知主动断开。
    pub fn send(&self, frame: Message) -> Result<(), SessionSendError> {
        let tx = match &self.tx {
            SessionQueue::Budgeted(sender) => return sender.send(frame),
            SessionQueue::Direct(tx) => tx,
        };
        match tx.try_send(frame) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                let _ = self.disconnect.send(true);
                Err(SessionSendError::Full)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SessionSendError::Closed),
        }
    }
}

/// 创建有界会话发送器及其消息、断开通知接收器。
///
/// 游戏 crate 可用它在不打开真实 socket 的情况下测试消息分发路径。
pub fn session_sender_channel(
    capacity: usize,
) -> (
    SessionSender,
    mpsc::Receiver<Message>,
    watch::Receiver<bool>,
) {
    let (tx, rx) = mpsc::channel(capacity);
    let (disconnect, disconnected) = watch::channel(false);
    (SessionSender::new(tx, disconnect), rx, disconnected)
}

#[cfg(test)]
fn runtime_session_sender_channel(
    capacity: usize,
) -> (
    SessionSender,
    mpsc::Receiver<message_queue::QueuedMessage>,
    watch::Receiver<bool>,
) {
    runtime_session_sender_channel_with_budget(capacity, message_queue::runtime_budget())
}

fn runtime_session_sender_channel_with_budget(
    capacity: usize,
    total_budget: Arc<Semaphore>,
) -> (
    SessionSender,
    mpsc::Receiver<message_queue::QueuedMessage>,
    watch::Receiver<bool>,
) {
    let (disconnect, disconnected) = watch::channel(false);
    let (tx, rx) = message_queue::message_channel_with_budget(
        capacity,
        MAX_OUTBOUND_BYTES,
        disconnect.clone(),
        total_budget,
    );
    (
        SessionSender {
            tx: SessionQueue::Budgeted(tx),
            disconnect,
        },
        rx,
        disconnected,
    )
}

pub type SessionSenders = Arc<Mutex<HashMap<SessionId, SessionSender>>>;

#[derive(Clone)]
pub struct StopSignal {
    rx: watch::Receiver<bool>,
}

#[cfg(test)]
fn cleanup_abandoned_room_after(
    room_service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    cleanup: RoomCleanupToken,
    grace: Duration,
) -> impl Future<Output = ()> {
    cleanup_abandoned_room_after_with_claim_cache(room_service, senders, cleanup, grace, None, None)
}

fn cleanup_abandoned_room_after_with_claim_cache(
    room_service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    cleanup: RoomCleanupToken,
    grace: Duration,
    cache: Option<Arc<dyn UserRoomClaimCache>>,
    server_id: Option<String>,
) -> impl Future<Output = ()> {
    let deadline = cleanup.disconnected_at + grace;
    async move {
        tokio::time::sleep_until(deadline).await;
        let released_room = cleanup.room_key.clone();
        let released_game = cleanup.game_id;
        let released_users = cleanup.official_user_ids.clone();
        let retired = {
            let mut room = room_service.lock().await;
            let dispatch = room.complete_scheduled_cleanup(cleanup);
            let retired = dispatch.is_some();
            if let Some(dispatch) = dispatch
                && let Err(error) = deliver(dispatch, &senders).await
            {
                warn!(?error, "failed to deliver disconnected-room cleanup event");
            }
            retired
        };
        if retired {
            if let (Some(cache), Some(server_id)) = (cache, server_id) {
                for user_id in released_users {
                    let claim = UserRoomClaim {
                        user_id,
                        game_id: released_game,
                        room_key: released_room.clone(),
                        server_id: server_id.clone(),
                    };
                    if let Err(error) = cache.release(claim).await {
                        warn!(%error, user_id, "failed to release official room claim after cleanup");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
async fn schedule_abandoned_room_cleanup(
    room_service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    cleanup: RoomCleanupToken,
    grace: Duration,
) -> tokio::task::JoinHandle<()> {
    schedule_abandoned_room_cleanup_with_claim_cache(
        room_service,
        senders,
        cleanup,
        grace,
        None,
        None,
    )
    .await
}

async fn schedule_abandoned_room_cleanup_with_claim_cache(
    room_service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    cleanup: RoomCleanupToken,
    grace: Duration,
    cache: Option<Arc<dyn UserRoomClaimCache>>,
    server_id: Option<String>,
) -> tokio::task::JoinHandle<()> {
    let cleanup_task = cleanup_abandoned_room_after_with_claim_cache(
        Arc::clone(&room_service),
        senders,
        cleanup.clone(),
        grace,
        cache,
        server_id,
    );
    let mut room = room_service.lock().await;
    let task = tokio::spawn(cleanup_task);
    room.track_cleanup_task(&cleanup, task.abort_handle());
    task
}

/// 创建一对运行时停止控制器和等待信号。
pub fn runtime_stop_channel() -> (RuntimeStopHandle, StopSignal) {
    let (tx, rx) = watch::channel(false);
    (RuntimeStopHandle { tx }, StopSignal::new(rx))
}

impl RuntimeStats {
    /// 返回服务实际绑定的监听地址。
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// 异步统计当前仍连接的 WebSocket 客户端数量。
    pub async fn client_count(&self) -> usize {
        self.senders.lock().await.len()
    }

    /// 异步统计当前房间数量。
    pub async fn room_count(&self) -> usize {
        let mut total = 0;
        for room_service in &self.room_services {
            total += room_service.lock().await.room_count();
        }
        total
    }

    /// 判断某房间指定座位是否正由 AI 临时接管。
    pub async fn room_position_is_ai_takeover(&self, room_key: &str, position: usize) -> bool {
        for room_service in &self.room_services {
            if room_service
                .lock()
                .await
                .room_position_is_ai_takeover(room_key, position)
            {
                return true;
            }
        }
        false
    }
}

impl RuntimeStopHandle {
    /// 发出停止信号；运行时停止接受新连接，等待已有连接清理后返回。
    pub fn stop(&self) {
        let _ = self.tx.send(true);
    }
}

impl StopSignal {
    /// 取出底层停止信号接收器，供需要直接监听 `watch` 的调用方使用。
    pub fn into_receiver(self) -> watch::Receiver<bool> {
        self.rx
    }

    fn is_stopped(&self) -> bool {
        *self.rx.borrow()
    }

    fn is_stopped_or_disconnected(&self) -> bool {
        self.is_stopped() || self.rx.has_changed().is_err()
    }

    fn new(rx: watch::Receiver<bool>) -> Self {
        Self { rx }
    }

    /// 等待 true 或控制端关闭；忽略 false 更新，若已停止则立即返回。
    pub async fn stopped(&mut self) {
        while !self.is_stopped() {
            if self.rx.changed().await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "runtime/tests/core.rs"]
mod tests;

#[cfg(test)]
#[path = "runtime/tests.rs"]
mod external_tests;

#[cfg(test)]
#[path = "runtime/tests/join_validation.rs"]
mod join_validation_tests;

#[cfg(test)]
#[path = "runtime/tests/registry.rs"]
mod registry_tests;

#[cfg(test)]
#[path = "runtime/tests/connection_cleanup.rs"]
mod connection_cleanup_tests;
