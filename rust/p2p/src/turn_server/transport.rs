use std::{
    any::Any,
    net::SocketAddr,
    ops::RangeInclusive,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures_util::FutureExt;
use stun::message::{CLASS_REQUEST, Getter, METHOD_ALLOCATE, Message};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use turn::relay::RelayAddressGenerator;
use util::Conn;

use super::failure::{CleanupFailures, discard_panic};

const MAX_RELAY_ATTEMPTS_PER_DATAGRAM: usize = 32;
// TURN Manager 不限制活跃 allocation；即使配置扩大 relay 端口范围，也封顶中继 socket 数。
pub(super) const MAX_ACTIVE_RELAY_SOCKETS: usize = 512;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(test)]
mod tests;

pub(super) struct RelayAllocationBudget {
    remaining: AtomicUsize,
    even_only: AtomicBool,
    active_relays: Arc<Semaphore>,
}

impl Default for RelayAllocationBudget {
    fn default() -> Self {
        Self {
            remaining: AtomicUsize::new(MAX_RELAY_ATTEMPTS_PER_DATAGRAM),
            even_only: AtomicBool::new(false),
            active_relays: Arc::new(Semaphore::new(MAX_ACTIVE_RELAY_SOCKETS)),
        }
    }
}

impl RelayAllocationBudget {
    fn reset(&self, packet: &[u8]) {
        self.remaining
            .store(MAX_RELAY_ATTEMPTS_PER_DATAGRAM, Ordering::Relaxed);
        let mut request = Message {
            raw: packet.to_vec(),
            ..Default::default()
        };
        // 这里只提供选端口提示；认证、属性合法性和协议响应仍由 Request 处理。
        let even_only = request.decode().is_ok()
            && request.typ.class == CLASS_REQUEST
            && request.typ.method == METHOD_ALLOCATE
            && turn::proto::evenport::EvenPort::default()
                .get_from(&request)
                .is_ok();
        self.even_only.store(even_only, Ordering::Relaxed);
    }

    fn claim(&self) -> Result<(), turn::Error> {
        self.remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(1)
            })
            .map(|_| ())
            .map_err(|_| turn::Error::ErrMaxRetriesExceeded)
    }

    fn reserve_relay_socket(&self) -> Result<OwnedSemaphorePermit, turn::Error> {
        Arc::clone(&self.active_relays)
            .try_acquire_owned()
            .map_err(|_| turn::Error::ErrMaxRetriesExceeded)
    }
}

pub(super) struct TrackedConn {
    // 字段按声明顺序释放；必须先释放底层 socket，再关闭最后一个完成通知发送端。
    inner: Arc<dyn Conn + Send + Sync>,
    _released: watch::Sender<()>,
    relay_budget: Option<Arc<RelayAllocationBudget>>,
    _allocation_permit: Option<OwnedSemaphorePermit>,
    cleanup_failures: Arc<CleanupFailures>,
}

impl TrackedConn {
    pub(super) fn new(inner: Arc<dyn Conn + Send + Sync>, released: watch::Sender<()>) -> Self {
        Self {
            inner,
            _released: released,
            relay_budget: None,
            _allocation_permit: None,
            cleanup_failures: Arc::default(),
        }
    }

    pub(super) fn control(
        inner: Arc<dyn Conn + Send + Sync>,
        released: watch::Sender<()>,
        relay_budget: Arc<RelayAllocationBudget>,
    ) -> Self {
        Self {
            inner,
            _released: released,
            relay_budget: Some(relay_budget),
            _allocation_permit: None,
            cleanup_failures: Arc::default(),
        }
    }

    fn with_allocation_permit(mut self, permit: OwnedSemaphorePermit) -> Self {
        self._allocation_permit = Some(permit);
        self
    }

    pub(super) fn track_cleanup(mut self, failures: Arc<CleanupFailures>) -> Self {
        self.cleanup_failures = failures;
        self
    }

    fn received(&self, packet: &[u8]) {
        if let Some(budget) = &self.relay_budget {
            budget.reset(packet);
        }
    }
}

#[async_trait]
impl Conn for TrackedConn {
    async fn connect(&self, address: SocketAddr) -> util::Result<()> {
        self.inner.connect(address).await
    }

    async fn recv(&self, buffer: &mut [u8]) -> util::Result<usize> {
        let result = self.inner.recv(buffer).await?;
        self.received(&buffer[..result]);
        Ok(result)
    }

    async fn recv_from(&self, buffer: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        let result = self.inner.recv_from(buffer).await?;
        // 每个 TURN 监听只有一个顺序处理报文的 read_loop，收到下一报文才重置额度。
        // 避免底层 EVEN-PORT 在只有奇数端口可用时无限调用分配器。
        self.received(&buffer[..result.0]);
        Ok(result)
    }

    async fn send(&self, buffer: &[u8]) -> util::Result<usize> {
        // 只限制底层 UDP 写入；取消整个 Request 会中断 allocation 等状态变更。
        tokio::time::timeout(WRITE_TIMEOUT, self.inner.send(buffer))
            .await
            .map_err(|_| util::Error::ErrTimeout)?
    }

    async fn send_to(&self, buffer: &[u8], address: SocketAddr) -> util::Result<usize> {
        tokio::time::timeout(WRITE_TIMEOUT, self.inner.send_to(buffer, address))
            .await
            .map_err(|_| util::Error::ErrTimeout)?
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }

    async fn close(&self) -> util::Result<()> {
        // Allocation 会忽略 close 返回的错误，但 panic 会跳过其他 relay。
        // 就地隔离并独立计数，让上层继续清理，停服时再汇总报告失败。
        let result = match std::panic::AssertUnwindSafe(async { self.inner.close().await })
            .catch_unwind()
            .await
        {
            Ok(result) => result,
            Err(payload) => {
                discard_panic(payload);
                Err(util::Error::Other("TURN transport cleanup panicked".into()))
            }
        };
        if result.is_err() {
            self.cleanup_failures.record();
        }
        result
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self.inner.as_any()
    }
}

pub(super) struct TrackedRelayAddressGenerator {
    inner: Box<dyn RelayAddressGenerator + Send + Sync>,
    released: watch::Sender<()>,
    relay_budget: Arc<RelayAllocationBudget>,
    port_range: RangeInclusive<u16>,
    cleanup_failures: Arc<CleanupFailures>,
}

impl TrackedRelayAddressGenerator {
    pub(super) fn new(
        inner: Box<dyn RelayAddressGenerator + Send + Sync>,
        released: watch::Sender<()>,
        relay_budget: Arc<RelayAllocationBudget>,
        port_range: RangeInclusive<u16>,
    ) -> Self {
        Self {
            inner,
            released,
            relay_budget,
            port_range,
            cleanup_failures: Arc::default(),
        }
    }

    pub(super) fn track_cleanup(mut self, failures: Arc<CleanupFailures>) -> Self {
        self.cleanup_failures = failures;
        self
    }

    async fn allocate_even(
        &self,
        use_ipv4: bool,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        let first = (u32::from(*self.port_range.start()) + 1) & !1;
        let last = u32::from(*self.port_range.end());
        if first > last {
            return Err(turn::Error::ErrMaxRetriesExceeded);
        }
        let count = (last - first) / 2 + 1;
        let start = rand::random_range(0..count);
        // 只探测范围内的偶数端口；同一请求不重复绑定同一候选，失败仍消耗预算。
        for offset in 0..count.min(MAX_RELAY_ATTEMPTS_PER_DATAGRAM as u32) {
            self.relay_budget.claim()?;
            let port = (first + 2 * ((start + offset) % count)) as u16;
            if let Ok(connection) = self.inner.allocate_conn(use_ipv4, port).await {
                return Ok(connection);
            }
        }
        Err(turn::Error::ErrMaxRetriesExceeded)
    }
}

#[async_trait]
impl RelayAddressGenerator for TrackedRelayAddressGenerator {
    fn validate(&self) -> Result<(), turn::Error> {
        self.inner.validate()
    }

    async fn allocate_conn(
        &self,
        use_ipv4: bool,
        requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        // 额度随已绑定或短期预留的 relay socket 持有；释放 socket 时自动归还。
        let allocation_permit = self.relay_budget.reserve_relay_socket()?;
        let (connection, address) =
            if requested_port == 0 && self.relay_budget.even_only.load(Ordering::Relaxed) {
                self.allocate_even(use_ipv4).await?
            } else {
                self.relay_budget.claim()?;
                self.inner.allocate_conn(use_ipv4, requested_port).await?
            };
        Ok((
            Arc::new(
                TrackedConn::new(connection, self.released.clone())
                    .with_allocation_permit(allocation_permit)
                    .track_cleanup(self.cleanup_failures.clone()),
            ),
            address,
        ))
    }
}
