use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SendError {
    Full,
    Closed,
}

#[derive(Clone)]
pub(super) struct Sender {
    tx: mpsc::Sender<QueuedMessage>,
    budget: Arc<Semaphore>,
    disconnect: watch::Sender<bool>,
}

pub(super) struct QueuedMessage {
    pub(super) message: Message,
    // 收发两侧均持有预算直到当前请求/写入完成或取消，出队不能提前归还。
    pub(super) _budget: OwnedSemaphorePermit,
}

impl Sender {
    pub(super) fn is_closed(&self) -> bool {
        *self.disconnect.borrow() || self.tx.is_closed()
    }

    pub(super) fn send(&self, message: Message) -> Result<(), SendError> {
        if *self.disconnect.borrow() {
            return Err(SendError::Closed);
        }
        let bytes = u32::try_from(message.len()).map_err(|_| self.reject(SendError::Full))?;
        let budget = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| self.reject(SendError::Full))?;
        self.tx
            .try_send(QueuedMessage {
                message,
                _budget: budget,
            })
            .map_err(|error| {
                self.reject(match error {
                    mpsc::error::TrySendError::Full(_) => SendError::Full,
                    mpsc::error::TrySendError::Closed(_) => SendError::Closed,
                })
            })
    }

    fn reject(&self, error: SendError) -> SendError {
        self.disconnect.send_replace(true);
        error
    }
}

pub(super) fn message_channel(
    capacity: usize,
    max_bytes: usize,
    disconnect: watch::Sender<bool>,
) -> (Sender, mpsc::Receiver<QueuedMessage>) {
    let (tx, rx) = mpsc::channel(capacity);
    (
        Sender {
            tx,
            budget: Arc::new(Semaphore::new(max_bytes)),
            disconnect,
        },
        rx,
    )
}

#[cfg(test)]
#[path = "tests/outbound.rs"]
mod tests;
