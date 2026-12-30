use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_tungstenite::tungstenite::Message;

const MAX_CONNECTION_BYTES: usize = 1024 * 1024;
pub(super) const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendError {
    Full,
    Closed,
}

pub(super) struct QueuedFrame {
    pub(super) message: Message,
    pub(super) queued_at: tokio::time::Instant,
    // 排队、等待鉴权和处理请求期间均持有预算，不能在出队时提前归还。
    pub(super) _budget: BytePermit,
}

pub(super) struct Sender {
    tx: mpsc::Sender<QueuedFrame>,
    connection_budget: Arc<Semaphore>,
    total_budget: Arc<Semaphore>,
}

pub(super) struct BytePermit {
    _connection: OwnedSemaphorePermit,
    _total: OwnedSemaphorePermit,
}

impl Sender {
    pub(super) fn try_send(&self, message: Message) -> Result<(), SendError> {
        let bytes = u32::try_from(message.len()).map_err(|_| SendError::Full)?;
        let connection = self
            .connection_budget
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| SendError::Full)?;
        let total = self
            .total_budget
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| SendError::Full)?;
        self.tx
            .try_send(QueuedFrame {
                message,
                queued_at: tokio::time::Instant::now(),
                _budget: BytePermit {
                    _connection: connection,
                    _total: total,
                },
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SendError::Full,
                mpsc::error::TrySendError::Closed(_) => SendError::Closed,
            })
    }
}

pub(super) fn runtime_budget() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_TOTAL_BYTES))
}

pub(super) fn channel(
    capacity: usize,
    total_budget: Arc<Semaphore>,
) -> (Sender, mpsc::Receiver<QueuedFrame>) {
    let (tx, rx) = mpsc::channel(capacity);
    (
        Sender {
            tx,
            connection_budget: Arc::new(Semaphore::new(MAX_CONNECTION_BYTES)),
            total_budget,
        },
        rx,
    )
}

#[cfg(test)]
#[path = "tests/inbound_queue.rs"]
mod tests;
