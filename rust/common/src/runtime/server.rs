//! 统一监听入口、连接监督与停服排空。

use super::*;
use super::{
    accept_retry::AcceptRetry,
    listener_events::{ListenerEvent, ListenerEvents},
};
use crate::callback::{catch_callback, discard_callback_panic};
use anyhow::Context;

const OFFICIAL_ROOM_LEASE_CHECK_INTERVAL: Duration = Duration::from_secs(15);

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

pub(super) async fn run_game_registry_runtime_until_stopped_inner(
    config: RuntimeConfig,
    registry: GameRegistry,
    stop_signal: StopSignal,
    ready: Option<SyncSender<RuntimeStats>>,
    listener: Option<TcpListener>,
) -> anyhow::Result<RuntimeStats> {
    let (stop, signal) = runtime_stop_channel();
    let signal = signal.with_internal_stop(stop.clone());
    let startup_stop = stop_signal.clone();
    lifecycle::run_owned_runtime(
        run_game_registry_runtime(config, registry, signal, startup_stop, ready, listener),
        stop,
        stop_signal,
    )
    .await
}

pub(super) async fn run_game_registry_runtime(
    config: RuntimeConfig,
    registry: GameRegistry,
    mut stop_signal: StopSignal,
    mut startup_stop: StopSignal,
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
    let connection_slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let handshake_slots = Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES));
    let stats = RuntimeStats {
        room_services: registry
            .slots
            .iter()
            .map(|slot| Arc::clone(&slot.room_service))
            .collect(),
        senders: Arc::clone(&senders),
        listen_addr,
        #[cfg(test)]
        connection_slots: Arc::clone(&connection_slots),
        #[cfg(test)]
        handshake_slots: Arc::clone(&handshake_slots),
    };
    let startup = async {
        if !registry
            .set_context(Arc::clone(&senders), &mut stop_signal, &mut startup_stop)
            .await?
        {
            return anyhow::Ok(false);
        }
        if stop_signal.is_stopped_or_disconnected() || startup_stop.is_stopped_or_disconnected() {
            return anyhow::Ok(false);
        }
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
        anyhow::Ok(true)
    }
    .await;
    if matches!(&startup, Ok(false)) {
        drop(listener);
        lifecycle::close_games(&registry).await?;
        return Ok(stats);
    }
    if let Err(startup_error) = startup {
        // 初始化回调可能已登记房间和官方任务。先释放端口，再走正常清理，
        // 避免提前返回给宿主，导致数据库在已登记的结算完成前关闭。
        drop(listener);
        if let Err(cleanup_error) = lifecycle::close_games(&registry).await {
            error!(%startup_error, %cleanup_error, "websocket startup cleanup also failed");
            return Err(startup_error.context(format!(
                "websocket startup cleanup also failed: {cleanup_error:#}"
            )));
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
    let mut accept_retry = AcceptRetry::new();
    let mut connection_limit_diagnostics = diagnostics::ConnectionLimitDiagnostics::new();
    let mut handshake_limit_diagnostics = diagnostics::ConnectionLimitDiagnostics::new();
    let mut connections = JoinSet::new();
    let mut events = ListenerEvents::new();
    // 跨多次 accept / 回收保留同一个检查和截止时间，不阻塞监听，也不派生脱管任务。
    let mut lease_loss = Box::pin(wait_for_lease_loss(
        registry.user_room_claim_cache.as_deref(),
        config.service_name,
    ));

    enum AcceptEvent {
        Accepted(std::io::Result<(tokio::net::TcpStream, SocketAddr)>),
        RetryElapsed,
    }
    loop {
        let event = match events
            .next(
                async {
                    if accept_retry.is_waiting() {
                        accept_retry.wait().await;
                        AcceptEvent::RetryElapsed
                    } else {
                        AcceptEvent::Accepted(listener.accept().await)
                    }
                },
                &mut connections,
                async {
                    tokio::select! {
                        biased;
                        _ = stop_signal.stopped() => {}
                        _ = &mut lease_loss => stop_signal.request_stop(),
                    }
                },
            )
            .await
        {
            ListenerEvent::Stopped => break,
            ListenerEvent::Reaped(result) => {
                finish_connection_task(result);
                continue;
            }
            ListenerEvent::Accepted(event) => event,
        };
        let accepted = match event {
            AcceptEvent::RetryElapsed => {
                accept_retry.retry();
                continue;
            }
            AcceptEvent::Accepted(Ok(connection)) => {
                accept_retry.reset();
                connection
            }
            AcceptEvent::Accepted(Err(error)) => {
                let retry_delay = accept_retry.failed();
                warn!(
                    service = config.service_name,
                    %error,
                    retry_in_ms = retry_delay.as_millis() as u64,
                    "listener accept failed; retrying"
                );
                continue;
            }
        };
        let (stream, peer) = accepted;
        let Ok(connection_permit) = Arc::clone(&connection_slots).try_acquire_owned() else {
            if let Some(rejected_connections) = connection_limit_diagnostics.record() {
                report_admission_limit(
                    rejected_connections,
                    "connections",
                    MAX_CONNECTIONS,
                    config.service_name,
                );
            }
            drop(stream);
            continue;
        };
        let Ok(handshake_permit) = Arc::clone(&handshake_slots).try_acquire_owned() else {
            if let Some(rejected_connections) = handshake_limit_diagnostics.record() {
                report_admission_limit(
                    rejected_connections,
                    "websocket_handshakes",
                    MAX_CONCURRENT_HANDSHAKES,
                    config.service_name,
                );
            }
            drop(stream);
            drop(connection_permit);
            continue;
        };
        let session_id = next_session.fetch_add(1, Ordering::Relaxed);
        let context = ConnectionContext {
            idle_timeout: config.idle_timeout,
            heartbeat_interval: effective_heartbeat_interval(
                config.heartbeat_interval,
                config.idle_timeout,
            ),
            senders: Arc::clone(&senders),
            registry: Arc::clone(&registry),
            stop_signal: stop_signal.clone(),
            connection_permit,
            handshake_permit,
        };

        connections.spawn(supervise_connection(
            handle_connection(stream, peer, session_id, context),
            session_id,
            peer,
        ));
    }

    // 外部停服可能打断进行中的检查，先归还它持有的缓存连接与租约锁再排空房间。
    drop(lease_loss);
    if let Some(rejected_connections) = connection_limit_diagnostics.finish() {
        report_admission_limit(
            rejected_connections,
            "connections",
            MAX_CONNECTIONS,
            config.service_name,
        );
    }

    if let Some(rejected_connections) = handshake_limit_diagnostics.finish() {
        report_admission_limit(
            rejected_connections,
            "websocket_handshakes",
            MAX_CONCURRENT_HANDSHAKES,
            config.service_name,
        );
    }

    // 先停止接受连接，再等所有连接完成自己的异步会话清理；不能直接 abort，
    // 否则已登记的房间成员和发送器会留在 RuntimeStats 中。
    drop(listener);
    while let Some(result) = connections.join_next().await {
        finish_connection_task(result);
    }
    // 连接退出后停止所有房间及清理计时器，再封闭官方任务登记；
    // 包括房间已清理但结算仍在运行的旧对局。
    // 等待期间不持有房间锁，允许已派发任务完成创建、结算及首次结束标记。
    lifecycle::close_games(&registry).await?;
    Ok(stats)
}

async fn wait_for_lease_loss(cache: Option<&dyn UserRoomClaimCache>, service: &'static str) {
    let Some(cache) = cache else {
        return std::future::pending().await;
    };
    // 直接安排首次检查，避免忽略首个 tick 时因调度延迟跳过整个检查周期。
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + OFFICIAL_ROOM_LEASE_CHECK_INTERVAL,
        OFFICIAL_ROOM_LEASE_CHECK_INTERVAL,
    );
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let check = async { cache.verify_server_lease().await };
        let Ok(result) = tokio::time::timeout(
            AUTHORIZATION_TIMEOUT,
            AssertUnwindSafe(check).catch_unwind(),
        )
        .await
        else {
            error!(
                service,
                "official room server lease check timed out; stopping service"
            );
            return;
        };
        match result {
            Ok(Ok(true)) => continue,
            Ok(Ok(false)) => error!(
                service,
                "official room server lease was lost; stopping service"
            ),
            Ok(Err(error)) => {
                error!(
                    service,
                    "official room server lease check failed; stopping service"
                );
                let _ = catch_callback(|| drop(error));
            }
            Err(panic) => {
                error!(
                    service,
                    "official room server lease check panicked; stopping service"
                );
                discard_callback_panic(panic);
            }
        }
        return;
    }
}

async fn supervise_connection(
    connection: impl Future<Output = anyhow::Result<()>>,
    session_id: SessionId,
    peer: SocketAddr,
) {
    match AssertUnwindSafe(connection).catch_unwind().await {
        Ok(Err(error)) => {
            debug!(session_id, peer = %peer, "connection ended with transport error");
            let _ = catch_callback(|| drop(error));
        }
        Ok(Ok(())) => debug!(session_id, peer = %peer, "connection closed"),
        Err(panic) => {
            error!(session_id, peer = %peer, "connection task panicked");
            // handle_connection 已完成异步清理，此处只安全释放异常载荷。
            discard_callback_panic(panic);
        }
    }
}

fn finish_connection_task(result: Result<(), tokio::task::JoinError>) {
    let Err(error) = result else { return };
    let failure_kind = if error.is_panic() {
        "panic"
    } else if error.is_cancelled() {
        "cancelled"
    } else {
        "join_error"
    };
    error!(failure_kind, "connection task failed");
    if error.is_panic() {
        discard_callback_panic(error.into_panic());
    }
}

fn report_admission_limit(
    rejected_connections: u64,
    admission_stage: &'static str,
    admission_limit: usize,
    service: &'static str,
) {
    warn!(
        target: "lan_game_security",
        rejected_connections,
        admission_stage,
        admission_limit,
        service,
        "connection admission limit reached; excess connections closed"
    );
}

#[cfg(test)]
mod tests;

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
