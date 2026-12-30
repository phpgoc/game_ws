use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::SyncSender,
    },
    time::Duration,
};

use anyhow::Context;
#[cfg(test)]
use futures_util::SinkExt;
use futures_util::{FutureExt, StreamExt};
use serde_json::Value;
use share_type_public::{
    CommonEvent, P2pRoutes, P2pSignalKind, P2pStartState, P2pWsCode, WsP2pJoinRequest,
    WsP2pJoinResponse, WsP2pNetworkResultRequest, WsP2pPeer, WsP2pPeerLeftEvent,
    WsP2pPeerStateEvent, WsP2pRefreshIceConfigRequest, WsP2pSignalEvent, WsP2pSignalRequest,
    WsP2pStartStateEvent, WsRequest, WsResponse, WsResponseCode, WsWithoutDataResponse,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore, watch},
    task::JoinSet,
};
use tokio_tungstenite::{
    accept_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::config::IceServiceConfig;
#[cfg(test)]
use tokio::sync::mpsc;

mod accept_retry;
mod authorization;
#[path = "../../common/src/runtime/budgeted_io.rs"]
mod budgeted_io;
mod connection_tasks;
mod diagnostics;
mod dispatch;
#[cfg(test)]
#[path = "runtime/tests/dispatch_ordering.rs"]
mod dispatch_ordering_tests;
mod handshake;
mod json_limits;
mod heartbeat;
#[cfg(test)]
#[path = "runtime/tests/heartbeat_timing.rs"]
mod heartbeat_timing_tests;
mod listener_events;
mod message_queue;
#[cfg(feature = "official")]
mod official_room;
mod outbound;
mod rate_limit;
#[path = "../../common/src/runtime/request_deadline.rs"]
mod request_deadline;
mod transport;
mod transport_diagnostics;
use accept_retry::AcceptRetry;
use connection_tasks::ConnectionTasks;
use diagnostics::{
    ConnectionFrameDiagnostics, ConnectionLimitDiagnostics, report_connection_limit,
};
use dispatch::PendingDispatch;
use handshake::HandshakeAdmission;
#[cfg(test)]
use handshake::MAX_CONCURRENT_HANDSHAKES;
use listener_events::{ListenerEvent, ListenerEvents};
use message_queue::{QueuedMessage, RuntimeBudgets, Sender, message_channel};
use outbound::write_messages;
use rate_limit::MessageRateLimiter;

const MAX_CANDIDATE_BYTES: usize = 16 * 1024;
const MAX_SDP_MID_BYTES: usize = 128;
const MAX_USERNAME_FRAGMENT_BYTES: usize = 256;
const MAX_GAME_BYTES: usize = 64;
const MAX_NAME_BYTES: usize = 48;
const MAX_ROOM_BYTES: usize = 128;
const MAX_SESSION_ID_BYTES: usize = 256;

const MAX_SDP_BYTES: usize = 256 * 1024;
// SDP 经 JSON 转义后最多扩为 6 倍，保留 envelope 余量且在解析 JSON 前限流量。
const MAX_SIGNALING_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(feature = "official")]
const OFFICIAL_ROOM_LEASE_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_TURN_PERMISSION_CHECKS: usize = 64;
const INBOUND_QUEUE_CAPACITY: usize = 32;
const MAX_INBOUND_BYTES: usize = 4 * 1024 * 1024;
const OUTBOUND_QUEUE_CAPACITY: usize = 64;
const MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_RETRY_MIN_DELAY: Duration = Duration::from_millis(100);
const ACCEPT_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);

fn effective_heartbeat_interval(requested: Duration, idle_timeout: Duration) -> Duration {
    requested.min(idle_timeout / 2)
}

struct ClientCountGuard {
    client_count: Arc<AtomicUsize>,
}

struct Delivery {
    sender: Sender,
    message: Message,
}

#[derive(Clone)]
struct Membership {
    key: RoomKey,
    position: usize,
}

#[derive(Clone)]
pub struct P2pRuntimeStats {
    state: Arc<Mutex<SignalingState>>,
    client_count: Arc<AtomicUsize>,
    #[cfg(test)]
    handshake_slots: Arc<tokio::sync::Semaphore>,
}

#[derive(Clone)]
struct Peer {
    session_id: SessionId,
    name: String,
    sender: Sender,
    turn_allowed: bool,
    direct_result: Option<bool>,
}

struct Room {
    peers: [Option<Peer>; 2],
    pairing_id: Option<String>,
    turn_offered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RoomKey {
    game: String,
    room: String,
}
type SessionId = u64;

pub type P2pTurnPermissionFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
pub type P2pTurnPermissionChecker =
    Arc<dyn Fn(Option<String>) -> P2pTurnPermissionFuture + Send + Sync>;

#[derive(Clone)]
pub struct P2pRuntimeOptions {
    #[cfg(feature = "official")]
    pub official_data: Option<data::DataContext>,
    /// Maximum concurrent accepted TCP connections, including pending handshakes
    /// and permission checks. Must be greater than zero.
    pub max_connections: usize,
    /// When present, both JOIN session IDs must pass this check before TURN is
    /// offered after a failed direct connection. All connections share at most
    /// 64 checks; queuing and checking share a ten-second deadline.
    ///
    /// Without a checker, the self-hosted server still tries STUN first and
    /// automatically falls back to its own TURN relay.
    pub turn_permission_checker: Option<P2pTurnPermissionChecker>,
}

impl Default for P2pRuntimeOptions {
    fn default() -> Self {
        Self {
            #[cfg(feature = "official")]
            official_data: None,
            max_connections: 4_096,
            turn_permission_checker: None,
        }
    }
}

impl P2pRuntimeOptions {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.max_connections > 0,
            "P2P max_connections must be greater than zero"
        );
        Ok(())
    }

    pub fn turn_permission_gated(checker: P2pTurnPermissionChecker) -> Self {
        Self {
            turn_permission_checker: Some(checker),
            ..Self::default()
        }
    }

    fn requires_turn_permission(&self) -> bool {
        self.turn_permission_checker.is_some()
    }
}

struct SignalingState {
    #[cfg(feature = "official")]
    claims: official_room::Claims,
    rooms: HashMap<RoomKey, Room>,
    memberships: HashMap<SessionId, Membership>,
    next_pairing_id: u64,
    queue_budgets: Arc<RuntimeBudgets>,
    turn_permission_slots: Arc<Semaphore>,
}

impl Default for SignalingState {
    fn default() -> Self {
        Self {
            #[cfg(feature = "official")]
            claims: official_room::Claims::default(),
            rooms: HashMap::new(),
            memberships: HashMap::new(),
            next_pairing_id: 0,
            queue_budgets: Arc::new(RuntimeBudgets::default()),
            turn_permission_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TURN_PERMISSION_CHECKS)),
        }
    }
}

fn deliver<'a>(deliveries: impl Into<PendingDispatch<'a>>) {
    deliveries.into().deliver();
}

fn event_delivery<T: serde::Serialize>(sender: Sender, code: P2pWsCode, data: &T) -> Delivery {
    serialized_delivery(
        sender,
        &CommonEvent {
            code: code as i32,
            data,
        },
    )
}

fn start_state_delivery(sender: Sender, state: P2pStartState) -> Delivery {
    event_delivery(
        sender,
        P2pWsCode::START_STATE,
        &WsP2pStartStateEvent { state },
    )
}

async fn forward_signal<'a>(
    state: &'a Arc<Mutex<SignalingState>>,
    session_id: SessionId,
    sender: Sender,
    signal: WsP2pSignalRequest,
) -> PendingDispatch<'a> {
    if !signal_is_valid(&signal) {
        return vec![response_delivery(
            sender,
            P2pRoutes::SIGNAL as i32,
            WsResponseCode::ERROR_FORMAT,
        )]
        .into();
    }
    let state = state.lock().await;
    // 等待房间锁期间可能已断线或停服，提交前按当前连接状态复查。
    if !sender.can_process_requests() {
        return Vec::new().into();
    }
    let (target, from_position) = {
        let Some(membership) = state.memberships.get(&session_id) else {
            return vec![response_delivery(
                sender,
                P2pRoutes::SIGNAL as i32,
                WsResponseCode::NOT_LOGIN,
            )]
            .into();
        };
        if signal.target_position == membership.position as i32 {
            return vec![response_delivery(
                sender,
                P2pRoutes::SIGNAL as i32,
                WsResponseCode::ERROR_FORMAT,
            )]
            .into();
        }
        let target = state
            .rooms
            .get(&membership.key)
            .filter(|room| room.accepts_pairing(signal.pairing_id.as_deref()))
            .and_then(|room| room.peers.get(signal.target_position as usize))
            .and_then(Option::as_ref)
            .cloned();
        (target, membership.position as i32)
    };
    let Some(target) = target else {
        return vec![response_delivery(
            sender,
            P2pRoutes::SIGNAL as i32,
            WsResponseCode::NO_PERMISSION,
        )]
        .into();
    };
    let event = WsP2pSignalEvent {
        from_position,
        kind: signal.kind,
        sdp: signal.sdp,
        candidate: signal.candidate,
        sdp_mid: signal.sdp_mid,
        sdp_m_line_index: signal.sdp_m_line_index,
        username_fragment: signal.username_fragment,
    };
    PendingDispatch::ordered(
        vec![
            event_delivery(target.sender, P2pWsCode::SIGNAL, &event),
            response_delivery(sender, P2pRoutes::SIGNAL as i32, WsResponseCode::OK),
        ],
        state,
    )
}

async fn report_network_result<'a>(
    state: &'a Arc<Mutex<SignalingState>>,
    ice_config: &IceServiceConfig,
    options: &P2pRuntimeOptions,
    session_id: SessionId,
    sender: Sender,
    result: WsP2pNetworkResultRequest,
) -> PendingDispatch<'a> {
    let mut state = state.lock().await;
    // 等待房间锁期间可能已断线或停服，提交前按当前连接状态复查。
    if !sender.can_process_requests() {
        return Vec::new().into();
    }
    let (start_state, targets, turn_targets) = {
        let Some(membership) = state.memberships.get(&session_id).cloned() else {
            return vec![response_delivery(
                sender,
                P2pRoutes::NETWORK_RESULT as i32,
                WsResponseCode::NOT_LOGIN,
            )]
            .into();
        };
        let Some(room) = state.rooms.get_mut(&membership.key) else {
            return vec![response_delivery(
                sender,
                P2pRoutes::NETWORK_RESULT as i32,
                WsResponseCode::NOT_LOGIN,
            )]
            .into();
        };
        if room.peers[1 - membership.position].is_none()
            || !room.accepts_pairing(result.pairing_id.as_deref())
        {
            return vec![response_delivery(
                sender,
                P2pRoutes::NETWORK_RESULT as i32,
                WsResponseCode::NO_PERMISSION,
            )]
            .into();
        }
        let Some(peer) = room.peers[membership.position].as_mut() else {
            return vec![response_delivery(
                sender,
                P2pRoutes::NETWORK_RESULT as i32,
                WsResponseCode::NOT_LOGIN,
            )]
            .into();
        };
        if peer.session_id != session_id {
            return vec![response_delivery(
                sender,
                P2pRoutes::NETWORK_RESULT as i32,
                WsResponseCode::NOT_LOGIN,
            )]
            .into();
        }
        peer.direct_result = Some(result.direct);

        let targets: Vec<Sender> = room
            .peers
            .iter()
            .filter_map(|peer| peer.as_ref().map(|peer| peer.sender.clone()))
            .collect();
        // 两端报告可能交错到达；只要一端当前仍确认直连成功，就不回退为等待状态。
        let direct_connected = room.peers.iter().any(|peer| {
            peer.as_ref()
                .is_some_and(|peer| peer.direct_result == Some(true))
        });
        if direct_connected {
            (Some(P2pStartState::DIRECT), targets, Vec::new())
        } else {
            let both_failed = room.peers.iter().all(|peer| {
                peer.as_ref()
                    .is_some_and(|peer| peer.direct_result == Some(false))
            });
            if !both_failed {
                (Some(P2pStartState::WAITING_NETWORK), targets, Vec::new())
            } else {
                let both_allowed = room
                    .peers
                    .iter()
                    .all(|peer| peer.as_ref().is_some_and(|peer| peer.turn_allowed));
                if !options.requires_turn_permission() || both_allowed {
                    let turn_targets = if room.turn_offered {
                        Vec::new()
                    } else {
                        room.turn_offered = true;
                        room.peers
                            .iter()
                            .enumerate()
                            .filter_map(|(position, peer)| {
                                let peer = peer.as_ref()?;
                                Some((peer.sender.clone(), peer.session_id, position))
                            })
                            .collect()
                    };
                    (Some(P2pStartState::WAITING_TURN), targets, turn_targets)
                } else {
                    (Some(P2pStartState::BLOCKED), targets, Vec::new())
                }
            }
        }
    };

    let mut deliveries = vec![response_delivery(
        sender,
        P2pRoutes::NETWORK_RESULT as i32,
        WsResponseCode::OK,
    )];
    if let Some(start_state) = start_state {
        deliveries.extend(
            targets
                .into_iter()
                .map(|target| start_state_delivery(target, start_state)),
        );
    }
    for (target, target_session_id, position) in turn_targets {
        match ice_config.issue_event(target_session_id, position) {
            Ok(event) => deliveries.push(event_delivery(target, P2pWsCode::ICE_CONFIG, &event)),
            Err(_) => deliveries.push(response_delivery(
                target,
                P2pRoutes::NETWORK_RESULT as i32,
                WsResponseCode::NO_PERMISSION,
            )),
        }
    }
    PendingDispatch::ordered(deliveries, state)
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    stream: TcpStream,
    _peer: SocketAddr,
    session_id: SessionId,
    state: Arc<Mutex<SignalingState>>,
    ice_config: Arc<IceServiceConfig>,
    options: Arc<P2pRuntimeOptions>,
    queue_budgets: Arc<RuntimeBudgets>,
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    mut stop_signal: watch::Receiver<bool>,
    handshake_permit: tokio::sync::OwnedSemaphorePermit,
) -> anyhow::Result<()> {
    let mut websocket_config = WebSocketConfig::default();
    websocket_config.max_message_size = Some(MAX_SIGNALING_MESSAGE_BYTES);
    websocket_config.max_frame_size = Some(MAX_SIGNALING_MESSAGE_BYTES);
    websocket_config.read_buffer_size = budgeted_io::READ_CHUNK_BYTES;
    let (stream, read_budget) =
        budgeted_io::BudgetedIo::new(stream, Arc::clone(&queue_budgets.inbound_transport));
    let socket = tokio::select! {
        biased;
        _ = wait_for_stop(&mut stop_signal) => return Ok(()),
        result = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            accept_async_with_config(stream, Some(websocket_config)),
        ) => result.context("P2P websocket handshake timed out")??,
    };
    drop(handshake_permit);
    #[cfg(feature = "official")]
    tracing::debug!(session_id, peer = %_peer, "p2p websocket connected");
    let (sink, mut source) = socket.split();
    let (disconnect, mut disconnected) = watch::channel(false);
    let (sender, receiver) = message_channel(
        OUTBOUND_QUEUE_CAPACITY,
        MAX_OUTBOUND_BYTES,
        disconnect.clone(),
    );
    let sender = sender
        .with_runtime_budget(Arc::clone(&queue_budgets.outbound))
        .with_stop_signal(stop_signal.clone());
    let heartbeat_sender = sender.clone();
    let writer_disconnect = disconnect.clone();
    let reader_disconnect = disconnect.clone();
    let heartbeat_disconnect = disconnect.clone();
    let (incoming_tx, mut incoming) =
        message_channel(INBOUND_QUEUE_CAPACITY, MAX_INBOUND_BYTES, disconnect);
    let incoming_tx = incoming_tx.with_runtime_budget(Arc::clone(&queue_budgets.inbound));

    let writer = transport::spawn(
        write_messages(sink, receiver, writer_disconnect.clone(), WRITE_TIMEOUT),
        writer_disconnect,
    );
    // 鉴权等待期间继续读取 Close / EOF；应用请求仍顺序执行，队列满则断开连接。
    let reader = transport::spawn(
        async move {
            let mut rate_limiter = MessageRateLimiter::new();
            loop {
                let frame = match read_budget
                    .read_with_timeout(idle_timeout, source.next())
                    .await
                {
                    Ok(Some(Ok(frame))) => frame,
                    Ok(Some(Err(_error))) => {
                        transport_diagnostics::read_failed(session_id, _peer, &_error);
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        tracing::debug!(session_id, "p2p websocket idle timeout");
                        break;
                    }
                };
                // 控制消息也消耗额度，不能用 Ping/Pong 绕过应用队列限制。
                if !rate_limiter.allow() {
                    tracing::warn!(
                        target: "lan_game_security", session_id, peer = %_peer,
                        "p2p inbound message rate limit exceeded"
                    );
                    break;
                }
                match frame {
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => {}
                }
                if incoming_tx
                    .send_with_transport_budget(frame, read_budget.take())
                    .is_err()
                {
                    tracing::warn!(
                        target: "lan_game_security", session_id,
                        "p2p inbound request queue unavailable"
                    );
                    break;
                }
            }
            read_budget.clear();
        },
        reader_disconnect,
    );
    let heartbeat = transport::spawn(
        heartbeat::run(heartbeat_sender, heartbeat_interval),
        heartbeat_disconnect,
    );

    let mut tasks = ConnectionTasks {
        reader,
        writer,
        heartbeat,
    };
    let mut frame_diagnostics = ConnectionFrameDiagnostics::new(session_id, _peer);
    let mut needs_leave = false;
    let request_loop = async {
        while let Some(QueuedMessage { message, queued_at, _budget }) = incoming.recv().await {
            let deadline = request_deadline::RequestDeadline::from_enqueue(queued_at);
            if deadline.expired() {
                break;
            }
            let text = match message {
                Message::Text(text) => text,
                Message::Binary(_) => {
                    frame_diagnostics.record("binary");
                    continue;
                }
                _ => continue,
            };
            if !json_limits::within_structure_limit(&text) {
                frame_diagnostics.record("json_structure");
                send_serialized(
                    &sender,
                    &WsWithoutDataResponse {
                        request_id: None,
                        route: 0,
                        code: WsResponseCode::ERROR_FORMAT,
                    },
                );
                continue;
            }
            let request = match serde_json::from_str::<WsRequest<Value>>(&text) {
                Ok(request) => request,
                Err(_) => {
                    frame_diagnostics.record("json");
                    send_serialized(
                        &sender,
                        &WsWithoutDataResponse {
                            request_id: None,
                            route: 0,
                            code: WsResponseCode::ERROR_FORMAT,
                        },
                    );
                    continue;
                }
            };
            let request_route = request.route;
            let request_id = request_id_from_data(&request.data);
            let work = handle_request(
                &state,
                &ice_config,
                &options,
                session_id,
                sender.clone().with_request_deadline(Some(deadline)),
                request,
            );
            let Some(mut deliveries) = deadline.run(work).await else {
                break;
            };
            // 已提交的房间变更必须连同通知一起完成，不再经过可取消的等待。
            if (request_route == P2pRoutes::JOIN as i32 || request_route == P2pRoutes::LEAVE as i32)
                && let Some(registered) = deliveries.membership(session_id)
            {
                needs_leave = registered;
            }
            annotate_request_id(&mut deliveries, request_route, request_id.as_deref());
            deliver(deliveries);
            if deadline.expired() {
                break;
            }
        }

        Ok(())
    };
    // 停止时取消当前握手/鉴权/读取等待，再沿统一出口执行异步退房。
    // catch_unwind 保证权限检查器 panic 也先释放会话与传输任务。
    let outcome = AssertUnwindSafe(async {
        tokio::select! {
            biased;
            _ = wait_for_stop(&mut stop_signal) => Ok(()),
            _ = disconnected.changed() => Ok(()),
            result = request_loop => result,
        }
    })
    .catch_unwind()
    .await;
    tasks.shutdown().await;
    // 读取任务已结束，先释放已取消的排队请求及共享预算，再等待退房锁。
    drop(incoming);
    // 未登记的连接不排队等锁退房。若提交时发生 panic，仍按原路径检查可能已写入的席位。
    if needs_leave || outcome.is_err() {
        deliver(leave_room(&state, session_id).await);
    }
    frame_diagnostics.finish();
    #[cfg(feature = "official")]
    tracing::debug!(session_id, peer = %_peer, "p2p websocket disconnected");
    match outcome {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn handle_request<'a>(
    state: &'a Arc<Mutex<SignalingState>>,
    ice_config: &IceServiceConfig,
    options: &Arc<P2pRuntimeOptions>,
    session_id: SessionId,
    sender: Sender,
    request: WsRequest<Value>,
) -> PendingDispatch<'a> {
    if !sender.can_process_requests() {
        return Vec::new().into();
    }
    #[cfg(feature = "official")]
    if let Some(context) = &options.official_data
        && [
            P2pRoutes::NETWORK_RESULT as i32,
            P2pRoutes::REFRESH_ICE_CONFIG as i32,
            P2pRoutes::SIGNAL as i32,
        ]
        .contains(&request.route)
        && !official_room::current(context, state, session_id).await
    {
        return vec![response_delivery(
            sender,
            request.route,
            WsResponseCode::NO_PERMISSION,
        )]
        .into();
    }
    match request.route {
        route if route == P2pRoutes::JOIN as i32 => {
            let Ok(join) = serde_json::from_value::<WsP2pJoinRequest>(request.data) else {
                return vec![response_delivery(
                    sender,
                    route,
                    WsResponseCode::ERROR_FORMAT,
                )]
                .into();
            };
            join_room(state, ice_config, options, session_id, sender, join).await
        }
        route if route == P2pRoutes::SIGNAL as i32 => {
            let Ok(signal) = serde_json::from_value::<WsP2pSignalRequest>(request.data) else {
                return vec![response_delivery(
                    sender,
                    route,
                    WsResponseCode::ERROR_FORMAT,
                )]
                .into();
            };
            forward_signal(state, session_id, sender, signal).await
        }
        route if route == P2pRoutes::LEAVE as i32 => {
            #[cfg(feature = "official")]
            if options.official_data.is_some() {
                let reservation = state.lock().await.claims.take(session_id);
                deliver(leave_room(state, session_id).await);
                if let Some(reservation) = reservation {
                    official_room::release(reservation).await;
                }
                return vec![response_delivery(sender, route, WsResponseCode::OK)].into();
            }
            let mut deliveries = leave_room(state, session_id).await;
            deliveries.push(response_delivery(sender, route, WsResponseCode::OK));
            deliveries
        }
        route if route == P2pRoutes::NETWORK_RESULT as i32 => {
            let Ok(result) = serde_json::from_value::<WsP2pNetworkResultRequest>(request.data)
            else {
                return vec![response_delivery(
                    sender,
                    route,
                    WsResponseCode::ERROR_FORMAT,
                )]
                .into();
            };
            report_network_result(state, ice_config, options, session_id, sender, result).await
        }
        route if route == P2pRoutes::REFRESH_ICE_CONFIG as i32 => {
            let Ok(refresh) =
                serde_json::from_value::<Option<WsP2pRefreshIceConfigRequest>>(request.data)
            else {
                return vec![response_delivery(
                    sender,
                    route,
                    WsResponseCode::ERROR_FORMAT,
                )]
                .into();
            };
            let pairing_id = refresh.and_then(|refresh| refresh.pairing_id);
            refresh_ice_config(state, ice_config, session_id, sender, pairing_id.as_deref()).await
        }
        route => vec![response_delivery(
            sender,
            route,
            WsResponseCode::NOT_IN_RANGE,
        )]
        .into(),
    }
}

/// 将请求 payload 中的合法 request_id 回显到同一路由的响应 envelope。
/// 事件消息没有 route，因此不会被错误地标记。
fn annotate_request_id(deliveries: &mut [Delivery], route: i32, request_id: Option<&str>) {
    let Some(request_id) = request_id else {
        return;
    };
    for delivery in deliveries {
        let Message::Text(text) = &mut delivery.message else {
            continue;
        };
        let Ok(mut value) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if value.get("route").and_then(Value::as_i64) != Some(route as i64) {
            continue;
        }
        value["request_id"] = Value::String(request_id.to_owned());
        *text = value.to_string().into();
    }
}

fn request_id_from_data(data: &Value) -> Option<String> {
    data.get("request_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 64 && value.is_ascii())
        .map(ToOwned::to_owned)
}

async fn join_room<'a>(
    state: &'a Arc<Mutex<SignalingState>>,
    ice_config: &IceServiceConfig,
    options: &Arc<P2pRuntimeOptions>,
    session_id: SessionId,
    sender: Sender,
    join: WsP2pJoinRequest,
) -> PendingDispatch<'a> {
    if !valid_identifier(&join.game, MAX_GAME_BYTES)
        || !valid_room(&join.room)
        || !valid_name(&join.name)
        || join.session_id.as_deref().is_some_and(|session_id| {
            session_id.is_empty()
                || session_id.len() > MAX_SESSION_ID_BYTES
                || session_id.chars().any(char::is_control)
        })
    {
        return vec![response_delivery(
            sender,
            P2pRoutes::JOIN as i32,
            WsResponseCode::ERROR_FORMAT,
        )]
        .into();
    }

    let key = RoomKey {
        game: join.game,
        room: join.room,
    };
    let (rejection, permission_slots) = {
        let state = state.lock().await;
        if !sender.can_process_requests() {
            return Vec::new().into();
        }
        let rejection = if state.memberships.contains_key(&session_id) {
            Some(WsResponseCode::NO_PERMISSION)
        } else if state
            .rooms
            .get(&key)
            .is_some_and(|room| room.peers.iter().all(Option::is_some))
        {
            Some(WsResponseCode::ROOM_FULL)
        } else {
            None
        };
        (rejection, Arc::clone(&state.turn_permission_slots))
    };
    #[cfg(feature = "official")]
    let rejection = rejection.filter(|code| {
        options.official_data.is_none() || !matches!(code, WsResponseCode::ROOM_FULL)
    });
    if let Some(code) = rejection {
        return vec![response_delivery(sender, P2pRoutes::JOIN as i32, code)].into();
    }

    // 查询期间不持有房间锁，写入席位前仍须重新检查成员身份和容量。
    #[cfg(feature = "official")]
    let (turn_allowed, reservation) = if let Some(context) = &options.official_data {
        match official_room::authorize(
            context,
            state,
            permission_slots,
            &key,
            join.session_id.as_deref(),
            &sender,
        )
        .await
        {
            Ok((allowed, reservation)) => (allowed, Some(reservation)),
            Err(response) => return vec![response].into(),
        }
    } else {
        (
            authorization::turn_allowed(options, permission_slots, join.session_id.clone()).await,
            None,
        )
    };
    #[cfg(not(feature = "official"))]
    let turn_allowed =
        authorization::turn_allowed(options, permission_slots, join.session_id.clone()).await;

    let mut state = state.lock().await;
    // 权限 Future 返回 Ready 的同一次 poll 内也可能已收到断线或停服标记。
    // 外层 select 不会在 Future 的每个 await 后重新检查，提交席位前必须再确认。
    if !sender.can_process_requests() {
        return Vec::new().into();
    }
    let (position, peer, ice_targets, peer_state_targets, start_state_targets, room_is_full) = {
        let SignalingState {
            rooms,
            memberships,
            next_pairing_id,
            #[cfg(feature = "official")]
            claims,
            ..
        } = &mut *state;
        if memberships.contains_key(&session_id) {
            return vec![response_delivery(
                sender,
                P2pRoutes::JOIN as i32,
                WsResponseCode::NO_PERMISSION,
            )]
            .into();
        }
        let room = rooms.entry(key.clone()).or_insert_with(Room::new);
        let available = room.peers.iter().position(Option::is_none);
        #[cfg(feature = "official")]
        let available = reservation
            .as_ref()
            .map_or(available, |held| claims.position(&key, room, held));
        let Some(position) = available else {
            if room.peers.iter().all(Option::is_none) {
                rooms.remove(&key);
            }
            return vec![response_delivery(
                sender,
                P2pRoutes::JOIN as i32,
                WsResponseCode::ROOM_FULL,
            )]
            .into();
        };
        let room_is_full = room.peers[1 - position].is_some();
        if room_is_full {
            let Some(next) = next_pairing_id.checked_add(1) else {
                return vec![response_delivery(
                    sender,
                    P2pRoutes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                )]
                .into();
            };
            *next_pairing_id = next;
            room.pairing_id = Some(next.to_string());
        }
        room.peers[position] = Some(Peer {
            session_id,
            name: join.name,
            // 席位跨请求保存，不能继承本次 JOIN 的期限。
            sender: sender.clone().with_request_deadline(None),
            turn_allowed,
            direct_result: None,
        });
        let peer = room.peers[1 - position].as_ref().map(|peer| WsP2pPeer {
            position: (1 - position) as i32,
            name: peer.name.clone(),
        });
        let ice_targets = if room_is_full {
            room.peers
                .iter()
                .enumerate()
                .filter_map(|(own_position, own)| {
                    let own = own.as_ref()?;
                    Some((own.sender.clone(), own.session_id, own_position))
                })
                .collect()
        } else {
            vec![(sender.clone(), session_id, position)]
        };
        let peer_state_targets = if room_is_full {
            room.peers
                .iter()
                .enumerate()
                .filter_map(|(own_position, own)| {
                    let own = own.as_ref()?;
                    let other = room.peers[1 - own_position].as_ref()?;
                    Some((
                        own.sender.clone(),
                        WsP2pPeerStateEvent {
                            pairing_id: room.pairing_id.clone(),
                            self_position: own_position as i32,
                            peer_position: (1 - own_position) as i32,
                            peer_name: other.name.clone(),
                            initiator: own_position == 0,
                        },
                    ))
                })
                .collect()
        } else {
            Vec::new()
        };
        let start_state_targets = room
            .peers
            .iter()
            .filter_map(|peer| peer.as_ref().map(|peer| peer.sender.clone()))
            .collect::<Vec<_>>();
        #[cfg(feature = "official")]
        if let Some(reservation) = reservation {
            claims.attach(&key, position, session_id, reservation);
        }
        memberships.insert(session_id, Membership { key, position });
        (
            position,
            peer,
            ice_targets,
            peer_state_targets,
            start_state_targets,
            room_is_full,
        )
    };

    let mut deliveries = vec![serialized_delivery(
        sender.clone(),
        &WsResponse {
            request_id: None,
            route: P2pRoutes::JOIN as i32,
            code: WsResponseCode::JOINED,
            data: WsP2pJoinResponse {
                self_position: position as i32,
                peer,
            },
        },
    )];
    for (target, target_session_id, target_position) in ice_targets {
        match ice_config.issue_event_with_turn(target_session_id, target_position, false) {
            Ok(event) => {
                deliveries.push(event_delivery(target, P2pWsCode::ICE_CONFIG, &event));
            }
            Err(_) => deliveries.push(response_delivery(
                target,
                P2pRoutes::JOIN as i32,
                WsResponseCode::NO_PERMISSION,
            )),
        }
    }
    for (target, event) in peer_state_targets {
        deliveries.push(event_delivery(target, P2pWsCode::PEER_STATE, &event));
    }
    let initial_state = if room_is_full {
        P2pStartState::WAITING_NETWORK
    } else {
        P2pStartState::WAITING_PEER
    };
    for target in start_state_targets {
        deliveries.push(start_state_delivery(target, initial_state));
    }
    PendingDispatch::ordered(deliveries, state)
}

async fn refresh_ice_config<'a>(
    state: &'a Arc<Mutex<SignalingState>>,
    ice_config: &IceServiceConfig,
    session_id: SessionId,
    sender: Sender,
    pairing_id: Option<&str>,
) -> PendingDispatch<'a> {
    let state = state.lock().await;
    // 等待房间锁期间可能已断线或停服，提交前按当前连接状态复查。
    if !sender.can_process_requests() {
        return Vec::new().into();
    }
    let membership_info = {
        state.memberships.get(&session_id).and_then(|membership| {
            let room = state.rooms.get(&membership.key)?;
            let peer = room.peers.get(membership.position)?.as_ref()?;
            (peer.session_id == session_id).then_some((membership.position, room))
        })
    };
    let Some((position, room)) = membership_info else {
        return vec![response_delivery(
            sender,
            P2pRoutes::REFRESH_ICE_CONFIG as i32,
            WsResponseCode::NOT_LOGIN,
        )]
        .into();
    };
    if !room.accepts_pairing(pairing_id) {
        return vec![response_delivery(
            sender,
            P2pRoutes::REFRESH_ICE_CONFIG as i32,
            WsResponseCode::NO_PERMISSION,
        )]
        .into();
    }

    let mut deliveries = vec![response_delivery(
        sender.clone(),
        P2pRoutes::REFRESH_ICE_CONFIG as i32,
        WsResponseCode::OK,
    )];
    match ice_config.issue_event_with_turn(session_id, position, room.turn_offered) {
        Ok(event) => deliveries.push(event_delivery(sender, P2pWsCode::ICE_CONFIG, &event)),
        Err(_) => deliveries.push(response_delivery(
            sender,
            P2pRoutes::REFRESH_ICE_CONFIG as i32,
            WsResponseCode::NO_PERMISSION,
        )),
    }
    PendingDispatch::ordered(deliveries, state)
}

async fn leave_room(
    state: &Arc<Mutex<SignalingState>>,
    session_id: SessionId,
) -> PendingDispatch<'_> {
    #[cfg(feature = "official")]
    let shared = state;
    let mut state = state.lock().await;
    let Some(membership) = state.memberships.remove(&session_id) else {
        return Vec::new().into();
    };
    #[cfg(feature = "official")]
    state.claims.disconnect(shared, session_id, &membership);
    let mut peer_delivery = None;
    let mut remove_room = false;
    if let Some(room) = state.rooms.get_mut(&membership.key) {
        room.peers[membership.position] = None;
        room.pairing_id = None;
        room.turn_offered = false;
        if let Some(peer) = room.peers[1 - membership.position].as_mut() {
            // A replacement peer needs a new direct-connect attempt and, if
            // necessary, a fresh pair of TURN credentials.
            peer.direct_result = None;
            peer_delivery = Some(event_delivery(
                peer.sender.clone(),
                P2pWsCode::PEER_LEFT,
                &WsP2pPeerLeftEvent {
                    peer_position: membership.position as i32,
                },
            ));
        }
        remove_room = room.peers.iter().all(Option::is_none);
    }
    if remove_room {
        state.rooms.remove(&membership.key);
    }
    PendingDispatch::ordered(peer_delivery.into_iter().collect(), state)
}

fn response_delivery(sender: Sender, route: i32, code: WsResponseCode) -> Delivery {
    serialized_delivery(
        sender,
        &WsWithoutDataResponse {
            request_id: None,
            route,
            code,
        },
    )
}

pub async fn run_p2p_listener(
    listener: TcpListener,
    ice_config: IceServiceConfig,
    idle_timeout: Duration,
    heartbeat_interval: Duration,
) -> anyhow::Result<()> {
    run_p2p_listener_with_options(
        listener,
        ice_config,
        idle_timeout,
        heartbeat_interval,
        P2pRuntimeOptions::default(),
    )
    .await
    .map(|_| ())
}

pub async fn run_p2p_listener_with_options(
    listener: TcpListener,
    ice_config: IceServiceConfig,
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    options: P2pRuntimeOptions,
) -> anyhow::Result<()> {
    let (_stop_tx, stop_rx) = watch::channel(false);
    run_p2p_listener_until_stopped_with_options(
        listener,
        ice_config,
        idle_timeout,
        heartbeat_interval,
        stop_rx,
        None,
        options,
    )
    .await
    .map(|_| ())
}

pub async fn run_p2p_listener_until_stopped(
    listener: TcpListener,
    ice_config: IceServiceConfig,
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    stop_signal: watch::Receiver<bool>,
    ready: Option<SyncSender<P2pRuntimeStats>>,
) -> anyhow::Result<P2pRuntimeStats> {
    run_p2p_listener_until_stopped_with_options(
        listener,
        ice_config,
        idle_timeout,
        heartbeat_interval,
        stop_signal,
        ready,
        P2pRuntimeOptions::default(),
    )
    .await
}

pub async fn run_p2p_listener_until_stopped_with_options(
    listener: TcpListener,
    ice_config: IceServiceConfig,
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    stop_signal: watch::Receiver<bool>,
    ready: Option<SyncSender<P2pRuntimeStats>>,
    options: P2pRuntimeOptions,
) -> anyhow::Result<P2pRuntimeStats> {
    crate::lifecycle::run_owned(
        move |signal| {
            run_p2p_listener_inner(
                listener,
                ice_config,
                idle_timeout,
                heartbeat_interval,
                signal,
                ready,
                options,
            )
        },
        stop_signal,
    )
    .await
}

async fn run_p2p_listener_inner(
    listener: TcpListener,
    ice_config: IceServiceConfig,
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    stop_signal: watch::Receiver<bool>,
    ready: Option<SyncSender<P2pRuntimeStats>>,
    options: P2pRuntimeOptions,
) -> anyhow::Result<P2pRuntimeStats> {
    options.validate()?;
    anyhow::ensure!(
        !idle_timeout.is_zero(),
        "P2P idle_timeout must be greater than zero"
    );
    anyhow::ensure!(
        !(idle_timeout / 2).is_zero(),
        "P2P idle_timeout is too short for a positive heartbeat interval"
    );
    anyhow::ensure!(
        !heartbeat_interval.is_zero(),
        "P2P heartbeat_interval must be greater than zero"
    );
    let now = tokio::time::Instant::now();
    anyhow::ensure!(
        now.checked_add(idle_timeout).is_some(),
        "P2P idle_timeout exceeds the monotonic clock range"
    );
    anyhow::ensure!(
        now.checked_add(heartbeat_interval).is_some(),
        "P2P heartbeat_interval exceeds the monotonic clock range"
    );
    let heartbeat_interval = effective_heartbeat_interval(heartbeat_interval, idle_timeout);
    let initial_state = SignalingState::default();
    let queue_budgets = Arc::clone(&initial_state.queue_budgets);
    let state = Arc::new(Mutex::new(initial_state));
    let client_count = Arc::new(AtomicUsize::new(0));
    let mut handshake_admission = HandshakeAdmission::new();
    let stats = P2pRuntimeStats {
        state: Arc::clone(&state),
        client_count: Arc::clone(&client_count),
        #[cfg(test)]
        handshake_slots: Arc::clone(&handshake_admission.slots),
    };
    let ice_config = Arc::new(ice_config);
    let options = Arc::new(options);
    let session_sequence = Arc::new(AtomicU64::new(1));
    let mut connections = JoinSet::new();
    let mut events = ListenerEvents::new();
    let mut accept_retry = AcceptRetry::new();
    let mut connection_limit_diagnostics = ConnectionLimitDiagnostics::new();
    let mut diagnostics_tick = tokio::time::interval(Duration::from_secs(1));
    diagnostics_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    if *stop_signal.borrow() || stop_signal.has_changed().is_err() {
        drop(listener);
        return Ok(stats);
    }
    if let Some(ready) = ready {
        ready.try_send(stats.clone()).map_err(|error| match error {
            std::sync::mpsc::TrySendError::Full(_) => anyhow::anyhow!("P2P ready channel is full"),
            std::sync::mpsc::TrySendError::Disconnected(_) => {
                anyhow::anyhow!("P2P ready receiver is disconnected")
            }
        })?;
    }

    let (runtime_stop, mut runtime_stop_signal) = watch::channel(false);
    let shutdown_monitor = tokio::spawn(forward_shutdown_signal(
        stop_signal,
        runtime_stop,
        wait_for_official_room_lease_loss(Arc::clone(&options)),
    ));

    enum AcceptEvent {
        Accepted(std::io::Result<(TcpStream, SocketAddr)>),
        RetryElapsed,
        DiagnosticsTick,
    }
    loop {
        let event = match events
            .next(
                async {
                    if accept_retry.is_waiting() {
                        tokio::select! {
                            _ = diagnostics_tick.tick() => AcceptEvent::DiagnosticsTick,
                            _ = accept_retry.wait() => AcceptEvent::RetryElapsed,
                        }
                    } else {
                        tokio::select! {
                            accepted = listener.accept() => AcceptEvent::Accepted(accepted),
                            _ = diagnostics_tick.tick() => AcceptEvent::DiagnosticsTick,
                        }
                    }
                },
                &mut connections,
                wait_for_stop(&mut runtime_stop_signal),
            )
            .await
        {
            ListenerEvent::Stopped => break,
            ListenerEvent::Reaped(result) => {
                connection_tasks::finish(result, "connection");
                continue;
            }
            ListenerEvent::Accepted(event) => event,
        };
        match event {
            AcceptEvent::Accepted(accepted) => {
                let (stream, peer) = match accepted {
                    Ok(connection) => {
                        accept_retry.reset();
                        connection
                    }
                    Err(error) => {
                        let retry_delay = accept_retry.failed();
                        tracing::warn!(
                            %error,
                            retry_in_ms = retry_delay.as_millis() as u64,
                            "p2p listener accept failed; retrying"
                        );
                        continue;
                    }
                };
                let Some(count_guard) =
                    ClientCountGuard::try_new(Arc::clone(&client_count), options.max_connections)
                else {
                    if let Some(rejected_connections) = connection_limit_diagnostics.record() {
                        report_connection_limit(rejected_connections, options.max_connections);
                    }
                    // 在握手或创建任务前拒绝，不为容量外连接分配等待任务。
                    drop(stream);
                    continue;
                };
                let Some(handshake_permit) = handshake_admission.try_acquire() else {
                    drop(stream);
                    drop(count_guard);
                    continue;
                };
                let session_id = session_sequence.fetch_add(1, Ordering::Relaxed);
                let state = Arc::clone(&state);
                let ice_config = Arc::clone(&ice_config);
                let options = Arc::clone(&options);
                let queue_budgets = Arc::clone(&queue_budgets);
                let connection_stop = runtime_stop_signal.clone();
                connections.spawn(async move {
                    let _count_guard = count_guard;
                    connection_tasks::supervise(
                        handle_connection(
                            stream,
                            peer,
                            session_id,
                            state,
                            ice_config,
                            options,
                            queue_budgets,
                            idle_timeout,
                            heartbeat_interval,
                            connection_stop,
                            handshake_permit,
                        ),
                        session_id,
                        peer,
                    )
                    .await;
                });
            }
            AcceptEvent::RetryElapsed => {
                accept_retry.retry();
            }
            AcceptEvent::DiagnosticsTick => {
                if let Some(rejected_connections) = connection_limit_diagnostics.report_due() {
                    report_connection_limit(rejected_connections, options.max_connections);
                }
                handshake_admission.report_if_due();
            }
        }
    }

    if let Some(rejected_connections) = connection_limit_diagnostics.finish() {
        report_connection_limit(rejected_connections, options.max_connections);
    }
    drop(listener);
    // 连接接收同一停止信号，自行退房并结束 writer / heartbeat 后才返回。
    while let Some(result) = connections.join_next().await {
        connection_tasks::finish(result, "connection");
    }
    shutdown_monitor
        .await
        .context("P2P shutdown monitor task failed")?;
    #[cfg(feature = "official")]
    {
        let claims = std::mem::take(&mut stats.state.lock().await.claims);
        claims.shutdown().await;
    }
    Ok(stats)
}

#[cfg(test)]
#[path = "runtime/tests/limits.rs"]
mod limits_tests;
#[cfg(test)]
#[path = "runtime/tests/shutdown.rs"]
mod shutdown_tests;
#[cfg(all(test, feature = "official"))]
#[path = "runtime/tests/transport_logging.rs"]
mod transport_logging_tests;

fn send_serialized<T: serde::Serialize>(sender: &Sender, payload: &T) {
    let text = serialize_payload(payload);
    let _ = sender.send(Message::Text(text.into()));
}

fn serialized_delivery<T: serde::Serialize>(sender: Sender, payload: &T) -> Delivery {
    let text = serialize_payload(payload);
    Delivery {
        sender,
        message: Message::Text(text.into()),
    }
}

fn serialize_payload<T: serde::Serialize>(payload: &T) -> String {
    serde_json::to_string(payload).unwrap_or_else(|_error| {
        #[cfg(feature = "official")]
        tracing::error!(error = %_error, "failed to serialize P2P websocket response");
        "{}".into()
    })
}

fn signal_is_valid(signal: &WsP2pSignalRequest) -> bool {
    if !(0..=1).contains(&signal.target_position) {
        return false;
    }
    match signal.kind {
        P2pSignalKind::OFFER | P2pSignalKind::ANSWER => {
            signal
                .sdp
                .as_deref()
                .is_some_and(|sdp| !sdp.is_empty() && sdp.len() <= MAX_SDP_BYTES)
                && signal.candidate.is_none()
                && signal.sdp_mid.is_none()
                && signal.sdp_m_line_index.is_none()
                && signal.username_fragment.is_none()
        }
        P2pSignalKind::ICE_CANDIDATE => {
            signal.sdp.is_none()
                && signal
                    .candidate
                    .as_deref()
                    .is_none_or(|candidate| candidate.len() <= MAX_CANDIDATE_BYTES)
                && signal
                    .sdp_mid
                    .as_deref()
                    .is_none_or(|sdp_mid| !sdp_mid.is_empty() && sdp_mid.len() <= MAX_SDP_MID_BYTES)
                && signal
                    .sdp_m_line_index
                    .is_none_or(|index| (0..=65_535).contains(&index))
                && signal.username_fragment.as_deref().is_none_or(|fragment| {
                    !fragment.is_empty() && fragment.len() <= MAX_USERNAME_FRAGMENT_BYTES
                })
        }
    }
}

fn valid_identifier(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn valid_name(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_NAME_BYTES
        && !value.chars().any(char::is_control)
}

fn valid_room(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_ROOM_BYTES
        && !value.chars().any(char::is_control)
}

pub(crate) async fn wait_for_stop(stop_signal: &mut watch::Receiver<bool>) {
    while !*stop_signal.borrow_and_update() {
        if stop_signal.changed().await.is_err() {
            return;
        }
    }
}

async fn forward_shutdown_signal(
    mut external_stop: watch::Receiver<bool>,
    runtime_stop: watch::Sender<bool>,
    lease_loss: impl Future<Output = anyhow::Result<()>>,
) {
    tokio::select! {
        biased;
        _ = wait_for_stop(&mut external_stop) => {}
        result = lease_loss => {
            if let Err(error) = result {
                tracing::error!(%error, "official P2P room server lease check failed; stopping service");
            }
        }
    }
    runtime_stop.send_replace(true);
}

async fn wait_for_official_room_lease_loss(options: Arc<P2pRuntimeOptions>) -> anyhow::Result<()> {
    #[cfg(feature = "official")]
    if let Some(context) = &options.official_data {
        // 首次唤醒可能已经晚于检查周期，不能把到期的检查当成启动 tick 丢弃。
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + OFFICIAL_ROOM_LEASE_CHECK_INTERVAL,
            OFFICIAL_ROOM_LEASE_CHECK_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let current = tokio::time::timeout(
                AUTHORIZATION_TIMEOUT,
                crate::official::run(
                    context,
                    data::service::game_room::verify_user_room_server_lease(),
                ),
            )
            .await
            .context("official P2P room server lease check timed out")??;
            anyhow::ensure!(current, "official P2P room server lease was lost");
        }
    }

    #[cfg(not(feature = "official"))]
    let _ = options;
    std::future::pending::<anyhow::Result<()>>().await
}

impl ClientCountGuard {
    fn try_new(client_count: Arc<AtomicUsize>, max_connections: usize) -> Option<Self> {
        client_count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < max_connections).then(|| count + 1)
            })
            .ok()?;
        Some(Self { client_count })
    }
}

impl Drop for ClientCountGuard {
    fn drop(&mut self) {
        self.client_count.fetch_sub(1, Ordering::Relaxed);
    }
}

impl P2pRuntimeStats {
    pub fn client_count(&self) -> usize {
        self.client_count.load(Ordering::Relaxed)
    }

    pub async fn room_count(&self) -> usize {
        self.state.lock().await.rooms.len()
    }
}

impl Room {
    fn new() -> Self {
        Self {
            peers: [None, None],
            pairing_id: None,
            turn_offered: false,
        }
    }

    fn accepts_pairing(&self, pairing_id: Option<&str>) -> bool {
        pairing_id.is_none_or(|id| self.pairing_id.as_deref() == Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel() -> (Sender, mpsc::Receiver<QueuedMessage>) {
        let (disconnect, _disconnected) = watch::channel(false);
        message_channel(OUTBOUND_QUEUE_CAPACITY, MAX_OUTBOUND_BYTES, disconnect)
    }

    fn ice_config() -> IceServiceConfig {
        IceServiceConfig::new(
            vec!["stun:stun.example.test:3478".into()],
            vec!["turn:turn.example.test:3478?transport=udp".into()],
            "runtime-test-secret".into(),
            600,
        )
        .expect("ICE config")
    }

    #[test]
    fn request_id_annotation_marks_only_matching_response_route() {
        let (sender, _receiver) = channel();
        let mut deliveries = vec![
            Delivery {
                sender: sender.clone(),
                message: Message::Text(r#"{"route":5001,"code":201,"data":{}}"#.to_owned().into()),
            },
            Delivery {
                sender,
                message: Message::Text(r#"{"code":5002,"data":{}}"#.to_owned().into()),
            },
        ];
        annotate_request_id(
            &mut deliveries,
            5001,
            request_id_from_data(&serde_json::json!({"request_id":"p2p-1"})).as_deref(),
        );
        let response = match &deliveries[0].message {
            Message::Text(text) => serde_json::from_str::<Value>(text).expect("response JSON"),
            _ => panic!("expected text response"),
        };
        let event = match &deliveries[1].message {
            Message::Text(text) => serde_json::from_str::<Value>(text).expect("event JSON"),
            _ => panic!("expected text event"),
        };
        assert_eq!(response["request_id"], "p2p-1");
        assert!(event.get("request_id").is_none());
    }

    #[tokio::test]
    async fn room_is_limited_to_two_and_disconnect_notifies_peer() {
        let state = Arc::new(Mutex::new(SignalingState::default()));
        let options = Arc::new(P2pRuntimeOptions::default());
        let (red_sender, mut red_rx) = channel();
        let (black_sender, _black_rx) = channel();
        let (third_sender, mut third_rx) = channel();
        for (session, sender, name) in [
            (1, red_sender, "red"),
            (2, black_sender, "black"),
            (3, third_sender, "third"),
        ] {
            deliver(
                join_room(
                    &state,
                    &ice_config(),
                    &options,
                    session,
                    sender,
                    WsP2pJoinRequest {
                        request_id: None,
                        game: "game_a".into(),
                        room: "room".into(),
                        name: name.into(),
                        session_id: None,
                    },
                )
                .await,
            );
        }
        let third_response = third_rx.recv().await.expect("third response");
        assert!(
            third_response
                .message
                .into_text()
                .expect("text")
                .contains("\"code\":409")
        );

        while red_rx.try_recv().is_ok() {}
        deliver(leave_room(&state, 2).await);
        let peer_left = red_rx.recv().await.expect("peer left");
        assert!(
            peer_left
                .message
                .into_text()
                .expect("text")
                .contains("\"code\":5004")
        );
    }

    #[tokio::test]
    async fn two_peers_receive_roles_and_signals() {
        let state = Arc::new(Mutex::new(SignalingState::default()));
        let options = Arc::new(P2pRuntimeOptions::default());
        let (red_sender, mut red_rx) = channel();
        let (black_sender, mut black_rx) = channel();
        let red = WsP2pJoinRequest {
            request_id: None,
            game: "game_a".into(),
            room: "room".into(),
            name: "red".into(),
            session_id: None,
        };
        deliver(join_room(&state, &ice_config(), &options, 1, red_sender.clone(), red).await);
        let black = WsP2pJoinRequest {
            request_id: None,
            game: "game_a".into(),
            room: "room".into(),
            name: "black".into(),
            session_id: None,
        };
        deliver(
            join_room(
                &state,
                &ice_config(),
                &options,
                2,
                black_sender.clone(),
                black,
            )
            .await,
        );

        let mut red_messages = Vec::new();
        while let Ok(message) = red_rx.try_recv() {
            red_messages.push(message.message.into_text().expect("text").to_string());
        }
        assert_eq!(
            red_messages
                .iter()
                .filter(|message| message.contains("\"code\":5001"))
                .count(),
            2,
            "the waiting peer receives a fresh STUN configuration when paired"
        );
        assert!(
            red_messages
                .iter()
                .filter(|message| message.contains("\"code\":5001"))
                .all(|message| message.contains("\"turn_enabled\":false"))
        );
        assert!(
            red_messages
                .iter()
                .any(|message| message.contains("\"code\":5002"))
        );

        let signal = WsP2pSignalRequest {
            request_id: None,
            pairing_id: None,
            target_position: 1,
            kind: P2pSignalKind::OFFER,
            sdp: Some("v=0".into()),
            candidate: None,
            sdp_mid: None,
            sdp_m_line_index: None,
            username_fragment: None,
        };
        deliver(forward_signal(&state, 1, red_sender, signal).await);
        let mut black_messages = Vec::new();
        while let Ok(message) = black_rx.try_recv() {
            black_messages.push(message.message.into_text().expect("text").to_string());
        }
        assert!(
            black_messages
                .iter()
                .any(|message| message.contains("\"code\":5003"))
        );
        assert!(
            black_messages
                .iter()
                .any(|message| message.contains("\"sdp\":\"v=0\""))
        );
    }
}
