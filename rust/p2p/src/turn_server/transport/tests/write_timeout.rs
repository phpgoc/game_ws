use super::*;
use std::sync::atomic::AtomicBool;
use tokio::sync::Notify;

struct PendingWrite {
    started: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

struct WriteGuard(Arc<AtomicBool>);

impl Drop for WriteGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Conn for PendingWrite {
    async fn connect(&self, _address: SocketAddr) -> util::Result<()> {
        Ok(())
    }

    async fn recv(&self, _buffer: &mut [u8]) -> util::Result<usize> {
        std::future::pending().await
    }

    async fn recv_from(&self, _buffer: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        std::future::pending().await
    }

    async fn send(&self, _buffer: &[u8]) -> util::Result<usize> {
        let _guard = WriteGuard(self.cancelled.clone());
        self.started.notify_one();
        std::future::pending().await
    }

    async fn send_to(&self, buffer: &[u8], _address: SocketAddr) -> util::Result<usize> {
        self.send(buffer).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok("127.0.0.1:3478".parse().unwrap())
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

#[tokio::test(start_paused = true)]
async fn pending_control_and_relay_writes_expire_and_drop_the_inner_operation() {
    for control in [false, true] {
        for addressed in [false, true] {
            let started = Arc::new(Notify::new());
            let cancelled = Arc::new(AtomicBool::new(false));
            let inner = Arc::new(PendingWrite {
                started: started.clone(),
                cancelled: cancelled.clone(),
            });
            let (released, _finished) = watch::channel(());
            let conn = if control {
                TrackedConn::control(inner, released, Arc::new(RelayAllocationBudget::default()))
            } else {
                TrackedConn::new(inner, released)
            };
            let address = "127.0.0.1:3479".parse().unwrap();
            let write = async {
                if addressed {
                    conn.send_to(b"pending", address).await
                } else {
                    conn.send(b"pending").await
                }
            };
            tokio::pin!(write);
            assert!(futures_util::poll!(&mut write).is_pending());
            started.notified().await;
            tokio::time::advance(std::time::Duration::from_secs(10)).await;
            let result = futures_util::poll!(&mut write);
            assert!(
                result.is_ready(),
                "a stalled UDP write must expire after ten seconds"
            );
            assert!(matches!(
                result,
                std::task::Poll::Ready(Err(util::Error::ErrTimeout))
            ));
            assert!(cancelled.load(Ordering::SeqCst));
        }
    }
}
