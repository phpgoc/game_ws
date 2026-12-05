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

use anyhow::Context;
use futures_util::{FutureExt, StreamExt};
use tokio::{
    net::{TcpListener, TcpStream},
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
    SessionId, SettingsBuilderResult,
    cli::parse_bind_cli,
    from_message,
    net::{resolve_host, resolve_port},
    room::RoomCleanupToken,
    to_text_message,
};

const MAX_CONNECTIONS: usize = 4_096;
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

mod heartbeat;
mod inbound_queue;
mod lifecycle;
mod listener;
mod message_queue;
mod outbound;
mod shutdown;
mod transport;
pub use listener::GameRegistryListener;
use outbound::write_messages;
pub use shutdown::RuntimeShutdownSignal;

struct ConnectionContext {
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    senders: SessionSenders,
    registry: Arc<GameRegistry>,
    stop_signal: StopSignal,
    connection_permit: OwnedSemaphorePermit,
}

struct ConnectionTasks {
    reader: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
    heartbeat: tokio::task::JoinHandle<()>,
}

impl Drop for ConnectionTasks {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
        self.heartbeat.abort();
    }
}

struct MessageRateLimiter {
    tokens: f64,
    last_refill: Instant,
}

impl MessageRateLimiter {
    fn new() -> Self {
        Self {
            tokens: INBOUND_MESSAGE_BURST,
            last_refill: Instant::now(),
        }
    }

    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens =
            (self.tokens + elapsed * INBOUND_MESSAGES_PER_SECOND).min(INBOUND_MESSAGE_BURST);
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoinAuthorization {
    pub can_create_room: bool,
    pub can_join_existing_room: bool,
    pub has_active_membership: bool,
    pub user_id: Option<i32>,
}

impl JoinAuthorization {
    pub const ALLOW_NONMEMBER: Self = Self {
        can_create_room: true,
        can_join_existing_room: true,
        has_active_membership: false,
        user_id: None,
    };
}

pub type JoinAuthorizationFuture =
    Pin<Box<dyn Future<Output = JoinAuthorization> + Send + 'static>>;

pub type StartAuthorizationFuture = Pin<Box<dyn Future<Output = bool> + Send + 'static>>;

pub trait GameHandler: Send + 'static {
    fn accepts_game_id(&self, game_id: share_type_public::GameId) -> bool {
        game_id == self.game_id()
    }

    fn after_common_request(
        &mut self,
        _room_service: &mut RoomService,
        _session_id: SessionId,
        _request: &ClientRequest,
        _dispatch: &mut Dispatch,
    ) {
        // Optional: override in games that need to enrich common responses/events.
    }

    fn normalize_common_request(&self, _request: &mut ClientRequest) {
        // Optional: override when a game needs to retire a formerly public common setting
        // without breaking older clients that still send it.
    }

    fn authorize_join(&self, _join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        Box::pin(async { JoinAuthorization::ALLOW_NONMEMBER })
    }

    fn requires_start_membership_refresh(&self) -> bool {
        false
    }

    fn refresh_start_membership(
        &self,
        _identity: OfficialStartIdentity,
    ) -> StartAuthorizationFuture {
        Box::pin(async { false })
    }

    fn supports_ai_players(&self) -> bool {
        false
    }

    /// 游戏可显式允许暂停期间读取牌桌状态等恢复请求。
    /// 游戏处理器仍负责检查会话及请求内容。
    fn allows_game_request_while_paused(&self, _route: i32) -> bool {
        false
    }

    /// 创建游戏状态。
    /// 在首个 JOIN 建房成功后立即调用，并将当前成员 populate 进去。
    fn build_game_state(&self) -> Box<dyn crate::game_state::GameState>;

    fn build_room_settings(&self) -> SettingsBuilderResult;

    fn game_id(&self) -> share_type_public::GameId;
    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch;
    fn set_context(&mut self, _senders: SessionSenders, _room_service: Arc<Mutex<RoomService>>) {
        // Optional: override in games that need access to senders/room_service for event loops
    }
}

struct GameSlot {
    handler: Arc<Mutex<Box<dyn GameHandler>>>,
    room_service: Arc<Mutex<RoomService>>,
}

/// 按 JOIN 中的 GameId 将连接分发到各自游戏运行时的注册表。
pub struct GameRegistry {
    slots_by_game_id: HashMap<i32, Arc<GameSlot>>,
    slots: Vec<Arc<GameSlot>>,
    allow_unbound_single_game_requests: bool,
    inbound_budget: Arc<Semaphore>,
    outbound_budget: Arc<Semaphore>,
}

impl Default for GameRegistry {
    fn default() -> Self {
        Self {
            slots_by_game_id: HashMap::new(),
            slots: Vec::new(),
            allow_unbound_single_game_requests: false,
            inbound_budget: inbound_queue::runtime_budget(),
            outbound_budget: message_queue::runtime_budget(),
        }
    }
}

impl GameRegistry {
    /// 创建空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册游戏处理器，并为其接受的所有 GameId 创建独立房间服务。
    pub fn register<H>(&mut self, handler: H) -> anyhow::Result<()>
    where
        H: GameHandler,
    {
        const GAME_IDS: [share_type_public::GameId; 13] = [
            share_type_public::GameId::ALL,
            share_type_public::GameId::LANDLORD,
            share_type_public::GameId::SHENYANG_MAHJONG,
            share_type_public::GameId::TEXAS_HOLD_EM,
            share_type_public::GameId::TRACTOR,
            share_type_public::GameId::OPEN_HOLD_EM,
            share_type_public::GameId::SHORT_DECK_HOLD_EM,
            share_type_public::GameId::OMAHA_HOLD_EM,
            share_type_public::GameId::P2P,
            share_type_public::GameId::UPGRADE,
            share_type_public::GameId::DOMINOES,
            share_type_public::GameId::WHO_IS_LANDLORD,
            share_type_public::GameId::NIANGNIANG,
        ];

        let accepted_ids = GAME_IDS
            .into_iter()
            .filter(|game_id| handler.accepts_game_id(*game_id))
            .collect::<Vec<_>>();
        anyhow::ensure!(
            !accepted_ids.is_empty(),
            "game handler accepts no registered GameId"
        );
        for game_id in &accepted_ids {
            anyhow::ensure!(
                !self.slots_by_game_id.contains_key(&i32::from(*game_id)),
                "GameId {game_id:?} is already registered"
            );
        }

        let room_service = Arc::new(Mutex::new(RoomService::with_ai_players_enabled(
            handler.supports_ai_players(),
        )));
        let handler: Arc<Mutex<Box<dyn GameHandler>>> = Arc::new(Mutex::new(Box::new(handler)));
        let slot = Arc::new(GameSlot {
            handler: Arc::clone(&handler),
            room_service: Arc::clone(&room_service),
        });
        for game_id in accepted_ids {
            self.slots_by_game_id
                .insert(i32::from(game_id), Arc::clone(&slot));
        }
        self.slots.push(Arc::clone(&slot));

        Ok(())
    }

    async fn set_context(&self, senders: SessionSenders) -> anyhow::Result<()> {
        for (index, slot) in self.slots.iter().enumerate() {
            let mut handler = slot.handler.lock().await;
            std::panic::catch_unwind(AssertUnwindSafe(|| {
                handler.set_context(Arc::clone(&senders), Arc::clone(&slot.room_service));
            }))
            .map_err(|_| anyhow::anyhow!("game context initialization panicked in slot {index}"))?;
        }
        Ok(())
    }

    fn slot_for_game_id(&self, game_id: share_type_public::GameId) -> Option<Arc<GameSlot>> {
        self.slots_by_game_id.get(&i32::from(game_id)).cloned()
    }

    fn first_slot(&self) -> Option<Arc<GameSlot>> {
        self.slots.first().cloned()
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub service_name: &'static str,
    pub listen_addr: String,
    /// Connection idle timeout. Must be positive and fit the monotonic clock.
    pub idle_timeout: Duration,
    /// Heartbeat interval. Must be positive and fit the monotonic clock.
    pub heartbeat_interval: Duration,
}

impl RuntimeConfig {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.idle_timeout.is_zero(),
            "websocket idle_timeout must be greater than zero"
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

#[derive(Clone)]
pub struct RuntimeStats {
    room_services: Vec<Arc<Mutex<RoomService>>>,
    senders: SessionSenders,
    listen_addr: SocketAddr,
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

async fn deliver(dispatch: Dispatch, senders: &SessionSenders) -> anyhow::Result<()> {
    let mut encoded = Vec::with_capacity(dispatch.messages.len());
    for message in dispatch.messages {
        encoded.push((message.recipient, to_text_message(&message.payload)?));
    }

    let senders = senders.lock().await;
    for (recipient, frame) in encoded {
        if let Some(tx) = senders.get(&recipient)
            && let Err(err) = tx.send(frame)
        {
            warn!(recipient, ?err, "outbound queue rejected frame");
        }
    }
    Ok(())
}

fn cleanup_abandoned_room_after(
    room_service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    cleanup: RoomCleanupToken,
    grace: Duration,
) -> impl Future<Output = ()> {
    // 构造时固定截止时间；任务登记等锁及首次轮询的延迟都计入宽限期。
    let deadline = tokio::time::Instant::now() + grace;
    async move {
        tokio::time::sleep_until(deadline).await;
        // 与请求和游戏循环保持相同的顺序：先变更房间，再在锁内把消息入队，
        // 避免旧房间的 DISBAND 晚于同一连接重新入房的 JOINED。
        let mut room = room_service.lock().await;
        let dispatch = room.complete_scheduled_cleanup(cleanup);
        if let Some(dispatch) = dispatch
            && let Err(error) = deliver(dispatch, &senders).await
        {
            warn!(?error, "failed to deliver disconnected-room cleanup event");
        }
        drop(room);
    }
}

async fn schedule_abandoned_room_cleanup(
    room_service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    cleanup: RoomCleanupToken,
    grace: Duration,
) -> tokio::task::JoinHandle<()> {
    let cleanup_task =
        cleanup_abandoned_room_after(Arc::clone(&room_service), senders, cleanup.clone(), grace);
    let mut room = room_service.lock().await;
    let task = tokio::spawn(cleanup_task);
    room.track_cleanup_task(&cleanup, task.abort_handle());
    task
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    session_id: SessionId,
    context: ConnectionContext,
) -> anyhow::Result<()> {
    let ConnectionContext {
        idle_timeout,
        heartbeat_interval,
        senders,
        registry,
        mut stop_signal,
        connection_permit: _connection_permit,
    } = context;
    let mut websocket_config = WebSocketConfig::default();
    websocket_config.max_message_size = Some(64 * 1024);
    websocket_config.max_frame_size = Some(16 * 1024);
    let ws = tokio::select! {
        biased;
        _ = stop_signal.stopped() => return Ok(()),
        result = accept_websocket_with_timeout(
            stream, websocket_config, WEBSOCKET_HANDSHAKE_TIMEOUT,
        ) => result?,
    };
    let (sink, mut source) = ws.split();
    let (session_sender, rx, mut disconnect_rx) = runtime_session_sender_channel_with_budget(
        OUTBOUND_QUEUE_CAPACITY,
        Arc::clone(&registry.outbound_budget),
    );
    let heartbeat_tx = session_sender.clone();
    let writer_disconnect = session_sender.disconnect.clone();
    let reader_disconnect = session_sender.disconnect.clone();
    let reader_sender = session_sender.clone();
    let (incoming_tx, mut incoming) =
        inbound_queue::channel(INBOUND_QUEUE_CAPACITY, Arc::clone(&registry.inbound_budget));

    senders
        .lock()
        .await
        .insert(session_id, session_sender.clone());

    let writer = transport::spawn(
        write_messages(sink, rx, writer_disconnect, WRITE_TIMEOUT),
        session_sender.disconnect.clone(),
    );
    // 持续读取传输层，避免异步鉴权期间漏掉 Close / EOF；应用请求仍由主循环
    // 顺序执行，有界队列和读取侧限流防止等待上游时无限缓存请求。
    let reader = transport::spawn(
        async move {
            let mut rate_limiter = MessageRateLimiter::new();
            loop {
                let frame = match tokio::time::timeout(idle_timeout, source.next()).await {
                    Ok(Some(Ok(frame))) => frame,
                    Ok(Some(Err(error))) => {
                        debug!(session_id, peer = %peer, ?error, "connection reset, treating as disconnect");
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        debug!(session_id, peer = %peer, "idle timeout, closing connection");
                        break;
                    }
                };
                if !rate_limiter.allow() {
                    warn!(
                        target: "lan_game_security", session_id, peer = %peer,
                        "inbound message rate limit exceeded"
                    );
                    let _ = reader_sender.send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Policy,
                        reason: "message rate limit exceeded".into(),
                    })));
                    break;
                }
                match frame {
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => {}
                }
                if let Err(error) = incoming_tx.try_send(frame) {
                    let reason = match error {
                        inbound_queue::SendError::Full => "full",
                        inbound_queue::SendError::Closed => "closed",
                    };
                    warn!(
                        target: "lan_game_security", session_id, peer = %peer, reason,
                        "inbound request queue rejected frame"
                    );
                    break;
                }
            }
        },
        reader_disconnect,
    );
    let heartbeat = transport::spawn(
        heartbeat::run(heartbeat_tx, heartbeat_interval),
        session_sender.disconnect.clone(),
    );
    let mut tasks = ConnectionTasks {
        reader,
        writer,
        heartbeat,
    };
    let authorization_timeout = idle_timeout.min(AUTHORIZATION_TIMEOUT);
    // 在调用游戏处理器前记录实际登记过会话的 slot，首次 JOIN 的回调 panic
    // 也必须能断开临时会话；捕获范围内的锁会先随 future 释放，再执行清理。
    let mut connected_slot = None;
    let handle_requests = async {
        let mut bound_slot = if registry.allow_unbound_single_game_requests {
            let slot = registry
                .first_slot()
                .expect("game registry must contain at least one handler");
            connected_slot = Some(Arc::clone(&slot));
            let Some(mut room) = lifecycle::while_connected(
                slot.room_service.lock(),
                &mut stop_signal,
                &mut disconnect_rx,
            )
            .await
            else {
                return Ok(());
            };
            room.connect(session_id);
            drop(room);
            Some(slot)
        } else {
            None
        };
        let mut bound_game_id: Option<share_type_public::GameId> = None;

        loop {
            let frame = tokio::select! {
                biased;
                _ = stop_signal.stopped() => break,
                _ = disconnect_rx.changed() => {
                    break;
                },
                frame = incoming.recv() => {
                    let Some(frame) = frame else { break };
                    frame
                }
            };
            let inbound_queue::QueuedFrame {
                message: frame,
                _budget,
            } = frame;

            let mut request = match from_message::<ClientRequest>(frame) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(err) => {
                    warn!(
                        target: "lan_game_security",
                        session_id,
                        peer = %peer,
                        ?err,
                        "invalid ws frame, ignored"
                    );
                    continue;
                }
            };

            let request_route = request.route;
            let request_data = request.data.clone();

            let parsed_join = (request.route == share_type_public::Routes::JOIN as i32)
                .then(|| {
                    serde_json::from_value::<share_type_public::WsJoinRequest>(request.data.clone())
                        .ok()
                })
                .flatten();
            let requested_game_id = request
                .data
                .get("game_id")
                .and_then(serde_json::Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .and_then(|value| share_type_public::GameId::try_from(value).ok());
            let selected_slot = if request.route == share_type_public::Routes::JOIN as i32 {
                requested_game_id
                    .and_then(|game_id| registry.slot_for_game_id(game_id))
                    .or_else(|| bound_slot.clone())
            } else {
                bound_slot.clone().or_else(|| {
                    registry
                        .allow_unbound_single_game_requests
                        .then(|| registry.first_slot())
                        .flatten()
                })
            };

            let Some(slot) = selected_slot else {
                let fallback = registry
                    .first_slot()
                    .expect("game registry must contain at least one handler");
                let code = if request.route == share_type_public::Routes::JOIN as i32 {
                    if requested_game_id.is_some() {
                        share_type_public::WsResponseCode::WRONG_GAME
                    } else {
                        share_type_public::WsResponseCode::ERROR_FORMAT
                    }
                } else {
                    share_type_public::WsResponseCode::NOT_LOGIN
                };
                let Some(room) = lifecycle::while_connected(
                    fallback.room_service.lock(),
                    &mut stop_signal,
                    &mut disconnect_rx,
                )
                .await
                else {
                    break;
                };
                let mut dispatch = room.error_response(session_id, request.route, code);
                drop(room);
                annotate_request_id(&mut dispatch, session_id, request_route, &request_data);
                deliver(dispatch, &senders).await?;
                continue;
            };

            if let Some(join) = parsed_join.as_ref()
                && let Some(previous_game_id) = bound_game_id
                && previous_game_id != join.game_id
            {
                let Some(room) = lifecycle::while_connected(
                    slot.room_service.lock(),
                    &mut stop_signal,
                    &mut disconnect_rx,
                )
                .await
                else {
                    break;
                };
                let mut dispatch = room.error_response(
                    session_id,
                    request.route,
                    share_type_public::WsResponseCode::WRONG_GAME,
                );
                drop(room);
                annotate_request_id(&mut dispatch, session_id, request_route, &request_data);
                deliver(dispatch, &senders).await?;
                continue;
            }

            let preparation = async {
                slot.handler
                    .lock()
                    .await
                    .normalize_common_request(&mut request);
                let valid_join = if let Some(join) = parsed_join.as_ref() {
                    let handler = slot.handler.lock().await;
                    crate::room::join_validation::is_valid(join)
                        && handler.accepts_game_id(join.game_id)
                } else {
                    false
                };
                let join_authorization = if valid_join {
                    let join = parsed_join.as_ref().expect("membership join parsed");
                    // 授权 future 不借用 handler；数据库/缓存查询期间释放全服处理器锁。
                    let authorization = slot.handler.lock().await.authorize_join(join);
                    Some(
                        tokio::time::timeout(authorization_timeout, authorization)
                            .await
                            .context("JOIN authorization timed out")?,
                    )
                } else {
                    None
                };
                let refresh_start_membership = if request.route
                    == share_type_public::Routes::START as i32
                    && slot
                        .handler
                        .lock()
                        .await
                        .requires_start_membership_refresh()
                {
                    let identity = slot
                        .room_service
                        .lock()
                        .await
                        .official_start_identity(session_id);
                    Some(if let Some(identity) = identity {
                        let authorization = slot
                            .handler
                            .lock()
                            .await
                            .refresh_start_membership(identity.clone());
                        let authorized = tokio::time::timeout(authorization_timeout, authorization)
                            .await
                            .context("START authorization timed out")?;
                        Some((identity, authorized))
                    } else {
                        None
                    })
                } else {
                    None
                };
                Ok::<_, anyhow::Error>((join_authorization, refresh_start_membership))
            };
            let Some(prepared) =
                lifecycle::while_connected(preparation, &mut stop_signal, &mut disconnect_rx).await
            else {
                break;
            };
            let (join_authorization, refresh_start_membership) = prepared?;

            let provisional_slot = if request.route == share_type_public::Routes::JOIN as i32
                && bound_slot.is_none()
            {
                connected_slot = Some(Arc::clone(&slot));
                let Some(mut room) = lifecycle::while_connected(
                    slot.room_service.lock(),
                    &mut stop_signal,
                    &mut disconnect_rx,
                )
                .await
                else {
                    break;
                };
                room.connect(session_id);
                drop(room);
                Some(Arc::clone(&slot))
            } else {
                None
            };

            // 房间状态与由它生成的消息按同一顺序提交。这里只写有界发送队列，
            // 不等待网络；后台游戏循环也须持有房间锁直到消息全部入队。
            let Some((mut room, mut handler)) = lifecycle::while_connected(
                async {
                    let room = slot.room_service.lock().await;
                    let handler = slot.handler.lock().await;
                    (room, handler)
                },
                &mut stop_signal,
                &mut disconnect_rx,
            )
            .await
            else {
                break;
            };
            let dispatch = {
                let creates_room_on_join = parsed_join
                    .as_ref()
                    .is_some_and(|join| !room.room_exists(&join.password));
                let common_failure_token = room.game_request_failure_token(session_id);
                let common_dispatch = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    if join_authorization.is_some_and(|authorization| {
                        !authorization.can_join_existing_room
                            || (creates_room_on_join && !authorization.can_create_room)
                    }) {
                        Some(room.error_response(
                            session_id,
                            share_type_public::Routes::JOIN as i32,
                            share_type_public::WsResponseCode::NO_PERMISSION,
                        ))
                    } else {
                        room.handle_common_request_with_game_identity(
                            session_id,
                            &request,
                            |game_id| handler.accepts_game_id(game_id),
                            join_authorization
                                .as_ref()
                                .and_then(|authorization| authorization.user_id),
                            || handler.build_room_settings(),
                        )
                    }
                }));
                let common_dispatch = match common_dispatch {
                    Ok(dispatch) => dispatch,
                    Err(panic) => {
                        drop(handler);
                        if let Some(join) = parsed_join.as_ref() {
                            lifecycle::retire_failed_join(&mut room, &senders, session_id, join)
                                .await;
                        } else {
                            lifecycle::GameRequestFailure::new(common_failure_token, panic)
                                .retire(&mut room, &senders, session_id)
                                .await;
                        }
                        std::panic::resume_unwind(panic);
                    }
                };
                if let Some(mut dispatch) = common_dispatch {
                    // JOIN 成功后才能取得新房身份；QUIT 解绑后则沿用请求前身份。
                    // 回调可能部分修改游戏态，失败时不能只断开请求者而保留该局。
                    let completion_failure_token = room
                        .game_request_failure_token(session_id)
                        .or(common_failure_token);
                    // 通用路由的状态已提交。游戏扩展失败时，仍须把已提交的通知
                    // 按顺序交给其他成员；扩展可能改写整批消息，先保留独立快照。
                    let committed_dispatch = Dispatch {
                        messages: dispatch
                            .messages
                            .iter()
                            .filter(|message| message.recipient != session_id)
                            .cloned()
                            .collect(),
                    };
                    let mut initializing_room = false;
                    let completion = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        let join_succeeded = request.route == share_type_public::Routes::JOIN as i32
                        && dispatch.messages.iter().any(|delivery| {
                            delivery.recipient == session_id
                                && matches!(
                                    &delivery.payload,
                                    OutboundPayload::Response(RequestResponse::WithData(response))
                                        if response.route == share_type_public::Routes::JOIN as i32
                                            && response.code as i32
                                                == share_type_public::WsResponseCode::JOINED as i32
                                )
                        });
                        // 首个 JOIN 建房成功后，挂载游戏态，确保后续逻辑走具体游戏状态。
                        if join_succeeded
                            && creates_room_on_join
                            && let Some(join) = parsed_join.as_ref()
                            && room.room_key_of(session_id).as_deref()
                                == Some(join.password.as_str())
                        {
                            let room_key = join.password.clone();
                            initializing_room = true;
                            room.initialize_room_game_state(&room_key, || {
                                handler.build_game_state()
                            });
                            initializing_room = false;
                        }
                        if join_succeeded
                            && let (Some(join), Some(authorization)) =
                                (parsed_join.as_ref(), join_authorization)
                            && room.room_key_of(session_id).as_deref()
                                == Some(join.password.as_str())
                        {
                            room.set_session_active_membership(
                                session_id,
                                authorization.has_active_membership,
                            );
                        }
                        handler.after_common_request(
                            &mut room,
                            session_id,
                            &request,
                            &mut dispatch,
                        );
                    }));
                    if let Err(panic) = completion {
                        // 请求者仍沿既有 panic 出口断开，不能确认其游戏扩展已完成。
                        // 初始化未完成时移除房间，不能留下可跳过工厂的占位状态；
                        // 其余扩展先保留已提交通知，再按身份终止受损房间；
                        // 丢弃部分游戏消息，且不能终止回调中重建的同名新房间。
                        drop(handler);
                        if initializing_room {
                            if let Some(join) = parsed_join.as_ref() {
                                lifecycle::retire_failed_join(
                                    &mut room, &senders, session_id, join,
                                )
                                .await;
                            }
                        } else {
                            if let Err(error) = deliver(committed_dispatch, &senders).await {
                                warn!(
                                    session_id,
                                    ?error,
                                    "failed to deliver committed common events after game callback panic"
                                );
                            }
                            lifecycle::GameRequestFailure::new(completion_failure_token, panic)
                                .retire(&mut room, &senders, session_id)
                                .await;
                        }
                        std::panic::resume_unwind(panic);
                    }
                    dispatch
                } else {
                    match lifecycle::handle_game_request(
                        &mut room,
                        handler.as_mut(),
                        session_id,
                        request,
                        refresh_start_membership.as_ref(),
                    ) {
                        Ok(dispatch) => dispatch,
                        Err(failure) => {
                            drop(handler);
                            failure.retire(&mut room, &senders, session_id).await
                        }
                    }
                }
            };
            drop(handler);

            let joined_room = request_route == share_type_public::Routes::JOIN as i32
                && room.room_key_of(session_id).is_some();
            let mut dispatch = dispatch;
            annotate_request_id(&mut dispatch, session_id, request_route, &request_data);
            deliver(dispatch, &senders).await?;
            drop(room);

            if joined_room && bound_slot.is_none() {
                bound_slot = Some(Arc::clone(&slot));
                bound_game_id = parsed_join.as_ref().map(|join| join.game_id);
            } else if provisional_slot.is_some() && !joined_room {
                let provisional = provisional_slot.expect("checked above");
                let (cleanup_dispatch, cleanup) = provisional
                    .room_service
                    .lock()
                    .await
                    .disconnect_with_cleanup_grace(session_id);
                connected_slot = None;
                deliver(cleanup_dispatch, &senders).await?;
                if let Some(cleanup) = cleanup {
                    schedule_abandoned_room_cleanup(
                        Arc::clone(&provisional.room_service),
                        Arc::clone(&senders),
                        cleanup,
                        LAST_HUMAN_DISCONNECT_GRACE,
                    )
                    .await;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let outcome = AssertUnwindSafe(handle_requests).catch_unwind().await;

    // 无论循环返回错误还是 panic，先关闭传输任务，避免已失效会话继续占用 socket。
    tasks.reader.abort();
    tasks.writer.abort();
    tasks.heartbeat.abort();
    let _ = tokio::join!(&mut tasks.reader, &mut tasks.writer, &mut tasks.heartbeat);
    // 排队请求已取消，不再等待房间锁才释放其 payload 和全服入站预算。
    // 读取任务已结束，丢弃 receiver 后不会再有新帧入队。
    drop(incoming);
    senders.lock().await.remove(&session_id);
    let cleanup_result = if let Some(slot) = connected_slot {
        let mut room = slot.room_service.lock().await;
        let (disconnect_dispatch, cleanup) = room.disconnect_with_cleanup_grace(session_id);
        let result = deliver(disconnect_dispatch, &senders).await;
        drop(room);
        if let Some(cleanup) = cleanup {
            schedule_abandoned_room_cleanup(
                Arc::clone(&slot.room_service),
                Arc::clone(&senders),
                cleanup,
                LAST_HUMAN_DISCONNECT_GRACE,
            )
            .await;
        }
        result
    } else {
        Ok(())
    };
    match outcome {
        Ok(result) => result.and(cleanup_result),
        Err(panic) => {
            if let Err(error) = cleanup_result {
                warn!(
                    session_id,
                    ?error,
                    "failed to deliver panicked connection cleanup"
                );
            }
            std::panic::resume_unwind(panic)
        }
    }
}

async fn accept_websocket_with_timeout(
    stream: TcpStream,
    config: WebSocketConfig,
    handshake_timeout: Duration,
) -> anyhow::Result<tokio_tungstenite::WebSocketStream<TcpStream>> {
    tokio::time::timeout(
        handshake_timeout,
        accept_async_with_config(stream, Some(config)),
    )
    .await
    .context("websocket handshake timed out")?
    .context("websocket handshake failed")
}

/// 将请求 payload 中的可选 request_id 回显到同一路由的私有响应，覆盖
/// common handler 和具体游戏 handler 的成功、失败分支。
fn annotate_request_id(
    dispatch: &mut Dispatch,
    session_id: SessionId,
    route: i32,
    data: &serde_json::Value,
) {
    let Some(request_id) = data
        .get("request_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 64 && value.is_ascii())
    else {
        return;
    };
    for delivery in &mut dispatch.messages {
        if delivery.recipient != session_id {
            continue;
        }
        match &mut delivery.payload {
            OutboundPayload::Response(RequestResponse::WithoutData(response))
                if response.route == route =>
            {
                response.request_id = Some(request_id.to_owned());
            }
            OutboundPayload::Response(RequestResponse::WithData(response))
                if response.route == route =>
            {
                response.request_id = Some(request_id.to_owned());
            }
            _ => {}
        }
    }
}

async fn run_game_server<H>(
    service_name: &'static str,
    host: Option<String>,
    port: Option<u16>,
    idle_timeout: Duration,
    handler: H,
) -> anyhow::Result<()>
where
    H: GameHandler,
{
    let host = resolve_host(host)?;
    let port = resolve_port(host, port)?;

    run_room_runtime(
        RuntimeConfig {
            service_name,
            listen_addr: format!("{host}:{port}"),
            idle_timeout,
            heartbeat_interval: Duration::from_secs(20),
        },
        handler,
    )
    .await
}

/// 解析通用命令行地址参数，并启动指定游戏的 WebSocket 服务。
pub async fn run_game_server_with_cli<H>(
    service_name: &'static str,
    idle_timeout: Duration,
    handler: H,
) -> anyhow::Result<()>
where
    H: GameHandler,
{
    let cli = parse_bind_cli();
    run_game_server(service_name, cli.host, cli.port, idle_timeout, handler).await
}

/// 与通用命令行入口相同，但在未指定 `--port` 时使用游戏自己的默认端口。
pub async fn run_game_server_with_cli_default_port<H>(
    service_name: &'static str,
    default_port: u16,
    idle_timeout: Duration,
    handler: H,
) -> anyhow::Result<()>
where
    H: GameHandler,
{
    let cli = parse_bind_cli();
    run_game_server(
        service_name,
        cli.host,
        cli.port.or(Some(default_port)),
        idle_timeout,
        handler,
    )
    .await
}

/// 解析通用命令行地址参数，并启动注册了多个游戏的 WebSocket 服务。
pub async fn run_game_registry_server_with_cli(
    service_name: &'static str,
    idle_timeout: Duration,
    registry: GameRegistry,
) -> anyhow::Result<()> {
    let (stop, stop_signal) = runtime_stop_channel();
    shutdown::run_until_shutdown(
        run_game_registry_server_with_cli_until_stopped(
            service_name,
            idle_timeout,
            registry,
            stop_signal,
        ),
        stop,
    )
    .await
}

/// 解析命令行地址参数，由宿主提供停止信号；本接口不注册系统信号。
pub async fn run_game_registry_server_with_cli_until_stopped(
    service_name: &'static str,
    idle_timeout: Duration,
    registry: GameRegistry,
    stop_signal: StopSignal,
) -> anyhow::Result<()> {
    GameRegistryListener::bind_with_cli(service_name, idle_timeout)
        .await?
        .run_until_stopped(registry, stop_signal)
        .await
        .map(|_| ())
}

/// 以给定配置启动房间运行时，SIGTERM 或 Ctrl+C 触发正常停服。
pub async fn run_room_runtime<H>(config: RuntimeConfig, handler: H) -> anyhow::Result<()>
where
    H: GameHandler,
{
    let (stop, stop_signal) = runtime_stop_channel();
    shutdown::run_until_shutdown(
        run_room_runtime_until_stopped(config, handler, stop_signal),
        stop,
    )
    .await
    .map(|_| ())
}

/// 以给定停止信号运行房间服务，并在停止后返回运行时统计信息。
pub async fn run_room_runtime_until_stopped<H>(
    config: RuntimeConfig,
    handler: H,
    stop_signal: StopSignal,
) -> anyhow::Result<RuntimeStats>
where
    H: GameHandler,
{
    let mut registry = GameRegistry::new();
    registry.register(handler)?;
    registry.allow_unbound_single_game_requests = true;
    run_game_registry_runtime_until_stopped_inner(config, registry, stop_signal, None, None).await
}

/// 运行注册表中的多个游戏，共用 WebSocket 监听端口。
pub async fn run_multi_game_runtime(
    config: RuntimeConfig,
    registry: GameRegistry,
) -> anyhow::Result<()> {
    let (stop, stop_signal) = runtime_stop_channel();
    shutdown::run_until_shutdown(
        run_multi_game_runtime_until_stopped(config, registry, stop_signal),
        stop,
    )
    .await
    .map(|_| ())
}

/// 运行多游戏房间服务，并在停止后返回聚合统计。
pub async fn run_multi_game_runtime_until_stopped(
    config: RuntimeConfig,
    registry: GameRegistry,
    stop_signal: StopSignal,
) -> anyhow::Result<RuntimeStats> {
    run_game_registry_runtime_until_stopped_inner(config, registry, stop_signal, None, None).await
}

/// 多游戏运行时在监听就绪后报告统计句柄，供集成测试使用。
pub async fn run_multi_game_runtime_until_stopped_with_ready(
    config: RuntimeConfig,
    registry: GameRegistry,
    stop_signal: StopSignal,
    ready: SyncSender<RuntimeStats>,
) -> anyhow::Result<RuntimeStats> {
    run_game_registry_runtime_until_stopped_inner(config, registry, stop_signal, Some(ready), None)
        .await
}

async fn run_game_registry_runtime_until_stopped_inner(
    config: RuntimeConfig,
    registry: GameRegistry,
    stop_signal: StopSignal,
    ready: Option<SyncSender<RuntimeStats>>,
    listener: Option<TcpListener>,
) -> anyhow::Result<RuntimeStats> {
    let (stop, signal) = runtime_stop_channel();
    lifecycle::run_owned_runtime(
        run_game_registry_runtime(config, registry, signal, ready, listener),
        stop,
        stop_signal,
    )
    .await
}

async fn run_game_registry_runtime(
    config: RuntimeConfig,
    registry: GameRegistry,
    mut stop_signal: StopSignal,
    ready: Option<SyncSender<RuntimeStats>>,
    listener: Option<TcpListener>,
) -> anyhow::Result<RuntimeStats> {
    anyhow::ensure!(!registry.slots.is_empty(), "game registry is empty");
    config.validate()?;
    let listener = match listener {
        Some(listener) => listener,
        None => TcpListener::bind(&config.listen_addr)
            .await
            .with_context(|| format!("bind {} failed", config.listen_addr))?,
    };
    let listen_addr = listener
        .local_addr()
        .context("read websocket listen address")?;
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::new()));
    let stats = RuntimeStats {
        room_services: registry
            .slots
            .iter()
            .map(|slot| Arc::clone(&slot.room_service))
            .collect(),
        senders: Arc::clone(&senders),
        listen_addr,
    };
    let startup = async {
        registry.set_context(Arc::clone(&senders)).await?;
        if let Some(ready) = ready {
            ready.try_send(stats.clone()).map_err(|error| match error {
                std::sync::mpsc::TrySendError::Full(_) => {
                    anyhow::anyhow!("websocket ready channel is full")
                }
                std::sync::mpsc::TrySendError::Disconnected(_) => {
                    anyhow::anyhow!("websocket ready receiver is disconnected")
                }
            })?;
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(startup_error) = startup {
        // 初始化回调可能已登记房间和官方任务。先释放端口，再走正常清理，
        // 避免提前返回给宿主，导致数据库在已登记的结算完成前关闭。
        drop(listener);
        if let Err(cleanup_error) = lifecycle::close_games(&registry).await {
            error!(%startup_error, %cleanup_error, "websocket startup cleanup also failed");
        }
        return Err(startup_error);
    }
    debug!(
        service = config.service_name,
        listen = %format!(" ws://{listen_addr}"),
        registered_games = registry.slots_by_game_id.len(),
        "ws server started"
    );
    let registry = Arc::new(registry);

    let next_session = Arc::new(AtomicU64::new(1));
    let connection_slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut accept_retry_delay = ACCEPT_RETRY_MIN_DELAY;
    let mut connections = JoinSet::new();

    loop {
        let accepted = tokio::select! {
            biased;
            _ = stop_signal.stopped() => break,
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    error!(?error, "connection task failed");
                }
                continue;
            }
            result = listener.accept() => result,
        };
        let (stream, peer) = match accepted {
            Ok(connection) => {
                accept_retry_delay = ACCEPT_RETRY_MIN_DELAY;
                connection
            }
            Err(error) => {
                warn!(
                    service = config.service_name,
                    %error,
                    retry_in_ms = accept_retry_delay.as_millis() as u64,
                    "listener accept failed; retrying"
                );
                tokio::select! {
                    _ = stop_signal.stopped() => break,
                    _ = tokio::time::sleep(accept_retry_delay) => {}
                }
                accept_retry_delay = next_accept_retry_delay(accept_retry_delay);
                continue;
            }
        };
        let Ok(connection_permit) = Arc::clone(&connection_slots).try_acquire_owned() else {
            warn!(
                target: "lan_game_security",
                peer = %peer,
                max_connections = MAX_CONNECTIONS,
                "connection limit reached"
            );
            drop(stream);
            continue;
        };
        let session_id = next_session.fetch_add(1, Ordering::Relaxed);
        let context = ConnectionContext {
            idle_timeout: config.idle_timeout,
            heartbeat_interval: config.heartbeat_interval,
            senders: Arc::clone(&senders),
            registry: Arc::clone(&registry),
            stop_signal: stop_signal.clone(),
            connection_permit,
        };

        connections.spawn(async move {
            match AssertUnwindSafe(handle_connection(stream, peer, session_id, context))
                .catch_unwind()
                .await
            {
                Ok(Err(err)) => {
                    debug!(session_id, peer = %peer, ?err, "connection ended with transport error");
                }
                Ok(Ok(())) => debug!(session_id, peer = %peer, "connection closed"),
                Err(_) => {
                    error!(session_id, peer = %peer, "connection task panicked");
                }
            }
        });
    }

    // 先停止接受连接，再等所有连接完成自己的异步会话清理；不能直接 abort，
    // 否则已登记的房间成员和发送器会留在 RuntimeStats 中。
    drop(listener);
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            error!(?error, "connection task failed during shutdown");
        }
    }
    // 连接退出后停止所有房间及清理计时器，再封闭官方任务登记；
    // 包括房间已清理但结算仍在运行的旧对局。
    // 等待期间不持有房间锁，允许已派发任务完成创建、结算及首次结束标记。
    lifecycle::close_games(&registry).await?;
    Ok(stats)
}

fn next_accept_retry_delay(current: Duration) -> Duration {
    current.saturating_mul(2).min(ACCEPT_RETRY_MAX_DELAY)
}

/// 运行房间服务，在监听就绪后经同步通道报告统计句柄，供集成测试使用。
pub async fn run_room_runtime_until_stopped_with_ready<H>(
    config: RuntimeConfig,
    handler: H,
    stop_signal: StopSignal,
    ready: SyncSender<RuntimeStats>,
) -> anyhow::Result<RuntimeStats>
where
    H: GameHandler,
{
    let mut registry = GameRegistry::new();
    registry.register(handler)?;
    registry.allow_unbound_single_game_requests = true;
    run_game_registry_runtime_until_stopped_inner(config, registry, stop_signal, Some(ready), None)
        .await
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
mod tests {
    use std::{collections::HashMap, sync::mpsc::sync_channel, time::Duration};

    use share_type_public::GameId;
    use share_type_public::{WsResponseCode, WsWithoutDataResponse};
    use tokio_tungstenite::tungstenite::Message;

    use crate::{
        ClientRequest, Dispatch, GameSettings, RoomService, SessionId, game_state::SharedGameState,
    };

    use super::{
        GameHandler, INBOUND_MESSAGE_BURST, MessageRateLimiter, RuntimeConfig, SessionSendError,
        annotate_request_id, run_room_runtime_until_stopped_with_ready, runtime_stop_channel,
        session_sender_channel,
    };

    pub(super) struct TestHandler;

    #[test]
    fn inbound_rate_limiter_rejects_messages_past_burst() {
        let mut limiter = MessageRateLimiter::new();
        for _ in 0..INBOUND_MESSAGE_BURST as usize {
            assert!(limiter.allow());
        }
        assert!(!limiter.allow());
    }

    #[test]
    fn request_id_is_echoed_on_private_response_only() {
        let mut dispatch = Dispatch {
            messages: vec![crate::Delivery {
                recipient: 7,
                payload: crate::OutboundPayload::Response(crate::RequestResponse::WithoutData(
                    WsWithoutDataResponse {
                        request_id: None,
                        route: 10,
                        code: WsResponseCode::NO_PERMISSION,
                    },
                )),
            }],
        };
        annotate_request_id(
            &mut dispatch,
            7,
            10,
            &serde_json::json!({"request_id": "req-1"}),
        );
        let crate::OutboundPayload::Response(crate::RequestResponse::WithoutData(response)) =
            &dispatch.messages[0].payload
        else {
            panic!("expected response");
        };
        assert_eq!(response.request_id.as_deref(), Some("req-1"));
    }

    #[tokio::test]
    async fn full_outbound_queue_signals_disconnect() {
        let (sender, _rx, mut disconnected) = session_sender_channel(1);

        assert!(sender.send(Message::Text("first".into())).is_ok());
        assert_eq!(
            sender.send(Message::Text("second".into())),
            Err(SessionSendError::Full)
        );
        disconnected.changed().await.unwrap();
        assert!(*disconnected.borrow());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_reports_ready_and_stops_cleanly() {
        let (stop_handle, stop_signal) = runtime_stop_channel();
        let (ready_tx, ready_rx) = sync_channel(1);
        let runtime = tokio::spawn(run_room_runtime_until_stopped_with_ready(
            RuntimeConfig {
                service_name: "test",
                listen_addr: "127.0.0.1:0".to_string(),
                idle_timeout: Duration::from_secs(1),
                heartbeat_interval: Duration::from_secs(1),
            },
            TestHandler,
            stop_signal,
            ready_tx,
        ));

        let stats = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(stats.client_count().await, 0);
        assert_eq!(stats.room_count().await, 0);

        stop_handle.stop();
        let stopped_stats = runtime.await.unwrap().unwrap();
        assert_eq!(stopped_stats.client_count().await, 0);
        assert_eq!(stopped_stats.room_count().await, 0);
    }

    impl GameHandler for TestHandler {
        fn build_game_state(&self) -> Box<dyn crate::game_state::GameState> {
            Box::new(SharedGameState::new())
        }

        fn build_room_settings(&self) -> crate::SettingsBuilderResult {
            (GameSettings::new(1, 4), HashMap::new())
        }

        fn game_id(&self) -> GameId {
            GameId::ALL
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
}

#[cfg(test)]
#[path = "runtime/tests.rs"]
mod external_tests;

#[cfg(test)]
#[path = "runtime/tests/join_validation.rs"]
mod join_validation_tests;
