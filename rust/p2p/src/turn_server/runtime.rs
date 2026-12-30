use std::{collections::HashMap, io::ErrorKind, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Context;
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use turn::{
    allocation::{
        allocation_manager::{Manager, ManagerConfig},
        five_tuple::FiveTuple,
    },
    auth::AuthHandler,
    proto::{PROTO_UDP, lifetime::DEFAULT_LIFETIME},
    relay::RelayAddressGenerator,
    server::request::Request,
};
use util::Conn;

use super::{
    diagnostics::RequestDiagnostics,
    failure::{CleanupFailures, combine, contain, discard_panic},
    nonces,
    request_limits::AllocationRequestLimits,
};

// 与 turn::Server 的 UDP 接收边界相同；请求解码和响应均复用其 Request 实现。
const INBOUND_MTU: usize = 1500;
const RECEIVE_RETRY_DELAY: Duration = Duration::from_millis(10);

enum ReceiveOutcome {
    Datagram((usize, SocketAddr)),
    ConnectionReset,
}

pub(super) struct TurnRuntime {
    stop: watch::Sender<bool>,
    task: JoinHandle<anyhow::Result<()>>,
    stopped: watch::Receiver<()>,
    cleanup_failures: Arc<CleanupFailures>,
    #[cfg(test)]
    pub(super) nonces: Arc<Mutex<HashMap<String, Instant>>>,
    #[cfg(test)]
    pub(super) allocations: std::sync::Weak<Manager>,
}

impl TurnRuntime {
    pub(super) fn start(
        conn: Arc<dyn Conn + Send + Sync>,
        relay: Box<dyn RelayAddressGenerator + Send + Sync>,
        auth: Arc<dyn AuthHandler + Send + Sync>,
        realm: String,
        cleanup_failures: Arc<CleanupFailures>,
    ) -> anyhow::Result<Self> {
        relay.validate().context("validate embedded TURN relay")?;
        let allocations = Arc::new(Manager::new(ManagerConfig {
            relay_addr_generator: relay,
            alloc_close_notify: None,
        }));
        let nonces = Arc::new(Mutex::new(HashMap::new()));
        let (stop, signal) = watch::channel(false);
        let (running, stopped) = watch::channel(());
        let runtime_allocations = allocations.clone();
        let runtime_nonces = nonces.clone();
        let task = tokio::spawn(async move {
            run(
                conn,
                runtime_allocations,
                runtime_nonces,
                auth,
                realm,
                signal,
                running,
            )
            .await
        });
        Ok(Self {
            stop,
            task,
            stopped,
            cleanup_failures,
            #[cfg(test)]
            nonces,
            #[cfg(test)]
            allocations: Arc::downgrade(&allocations),
        })
    }

    pub(super) async fn wait_stopped(&mut self) {
        let _ = self.stopped.changed().await;
    }

    pub(super) async fn close(&mut self) -> anyhow::Result<()> {
        self.stop.send_replace(true);
        let result = match (&mut self.task).await {
            Ok(result) => result,
            Err(error) if error.is_panic() => {
                discard_panic(error.into_panic());
                Err(anyhow::anyhow!("embedded TURN task panicked"))
            }
            Err(_) => Err(anyhow::anyhow!("embedded TURN task cancelled")),
        };
        combine([result, self.cleanup_failures.result()])
    }
}

impl Drop for TurnRuntime {
    fn drop(&mut self) {
        // 丢弃或取消 close 仍通知同一个任务完成异步清理，不 abort 传输。
        self.stop.send_replace(true);
    }
}

async fn run(
    conn: Arc<dyn Conn + Send + Sync>,
    allocations: Arc<Manager>,
    nonces: Arc<Mutex<HashMap<String, Instant>>>,
    auth: Arc<dyn AuthHandler + Send + Sync>,
    realm: String,
    mut stop: watch::Receiver<bool>,
    running: watch::Sender<()>,
) -> anyhow::Result<()> {
    let mut diagnostics = RequestDiagnostics::new();
    // 请求或传输实现 panic 时仍先关闭 allocation，避免其后台任务保留 relay。
    let result = contain("TURN receive loop panicked", async {
        let mut sweep = tokio::time::interval(nonces::SWEEP_INTERVAL);
        sweep.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let server_addr = conn
            .local_addr()
            .map_err(turn::Error::from)
            .context("get embedded TURN listener address")?;
        let mut request_limits = AllocationRequestLimits::default();
        let mut buffer = [0; INBOUND_MTU];
        loop {
            let (size, source) = tokio::select! {
                biased;
                _ = async { let _ = stop.wait_for(|stopped| *stopped).await; } => break Ok(()),
                _ = sweep.tick() => {
                    nonces::maintain(&nonces, Instant::now()).await;
                    request_limits.retain_live_allocations(&allocations).await;
                    diagnostics.report_if_due();
                    continue;
                }
                received = receive(conn.as_ref(), &mut buffer) => match received {
                    Ok(ReceiveOutcome::Datagram(received)) => received,
                    Ok(ReceiveOutcome::ConnectionReset) => {
                        diagnostics.record_receive_reset();
                        continue;
                    }
                    Err(error) => break Err(error).context("receive embedded TURN datagram"),
                },
            };
            // 一个顺序请求最多创建一个 nonce，先留出容量，不依赖客户端再次提交旧挑战。
            nonces::reserve_challenge(&nonces).await;
            if let Some(rejection) = request_limits
                .check_and_record(
                    &allocations,
                    FiveTuple {
                        src_addr: source,
                        dst_addr: server_addr,
                        protocol: PROTO_UDP,
                    },
                    &buffer[..size],
                    &realm,
                    auth.as_ref(),
                    &nonces,
                )
                .await
            {
                diagnostics.record_request_quota_rejection();
                if let Err(error) = rejection.send(conn.as_ref(), source).await {
                    diagnostics.record(&error);
                }
                continue;
            }
            let mut request = Request {
                conn: conn.clone(),
                src_addr: source,
                buff: buffer[..size].to_vec(),
                allocation_manager: allocations.clone(),
                nonces: nonces.clone(),
                auth_handler: auth.clone(),
                realm: realm.clone(),
                channel_bind_timeout: DEFAULT_LIFETIME,
            };
            // 无效报文不能结束监听；不输出请求内容、凭证或攻击者提供的错误文本。
            if let Err(error) = request.handle_request().await {
                diagnostics.record(&error);
            }
        }
    })
    .await;
    // 接收结束后立即通知信令停服，不等待下方可能受阻的传输清理。
    // 通知不消费 JoinHandle；close 仍等待清理并返回同一个原始故障。
    drop(running);
    diagnostics.finish();
    let close_allocations = contain("TURN allocation cleanup panicked", async {
        allocations.close().await.context("close TURN allocations")
    })
    .await;
    let close_control = contain("TURN control cleanup panicked", async {
        // TrackedConn 将 close 错误写入共享计数；Manager 对 relay socket
        // 也会忽略错误，因此统一在 TurnRuntime::close 中汇总，避免漏报。
        let _ = conn.close().await;
        Ok(())
    })
    .await;
    combine([result, close_allocations, close_control])
}

async fn receive(
    conn: &(dyn Conn + Send + Sync),
    buffer: &mut [u8],
) -> util::Result<ReceiveOutcome> {
    loop {
        match conn.recv_from(buffer).await {
            Err(util::Error::Io(error)) if error.0.kind() == ErrorKind::Interrupted => {
                // 只重试中断；连续立即报错也须退避。外层 select 可取消等待并停服。
                tokio::time::sleep(RECEIVE_RETRY_DELAY).await;
            }
            Err(util::Error::Io(error)) if error.0.kind() == ErrorKind::ConnectionReset => {
                // UDP may report ICMP port-unreachable for a prior reply. Discard that
                // datagram and keep the bound listener available to other peers.
                tokio::time::sleep(RECEIVE_RETRY_DELAY).await;
                return Ok(ReceiveOutcome::ConnectionReset);
            }
            Ok(received) => return Ok(ReceiveOutcome::Datagram(received)),
            Err(error) => return Err(error),
        }
    }
}
