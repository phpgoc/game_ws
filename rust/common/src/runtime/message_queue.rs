use std::sync::Arc;

use super::SessionSendError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone)]
pub(super) struct Sender {
    tx: mpsc::Sender<QueuedMessage>,
    budget: Arc<Semaphore>,
    disconnect: watch::Sender<bool>,
}

pub(super) struct QueuedMessage {
    pub(super) message: Message,
    // 预算随消息保留至发送完成或取消，出队不能绕过限制。
    pub(super) _budget: OwnedSemaphorePermit,
}

impl Sender {
    pub(super) fn send(&self, message: Message) -> Result<(), SessionSendError> {
        if *self.disconnect.borrow() {
            return Err(SessionSendError::Closed);
        }
        let bytes =
            u32::try_from(message.len()).map_err(|_| self.reject(SessionSendError::Full))?;
        let budget = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| self.reject(SessionSendError::Full))?;
        self.tx
            .try_send(QueuedMessage {
                message,
                _budget: budget,
            })
            .map_err(|error| {
                self.reject(match error {
                    mpsc::error::TrySendError::Full(_) => SessionSendError::Full,
                    mpsc::error::TrySendError::Closed(_) => SessionSendError::Closed,
                })
            })
    }

    fn reject(&self, error: SessionSendError) -> SessionSendError {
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
#[path = "tests/message_queue.rs"]
mod tests;
