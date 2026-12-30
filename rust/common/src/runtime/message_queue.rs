use std::sync::Arc;

use super::SessionSendError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

mod serialization;
pub(super) use serialization::SendSerializedError;

const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Sender {
    tx: mpsc::Sender<QueuedMessage>,
    budget: Arc<Semaphore>,
    total_budget: Arc<Semaphore>,
    disconnect: watch::Sender<bool>,
}

pub(super) struct QueuedMessage {
    pub(super) message: Message,
    pub(super) queued_at: tokio::time::Instant,
    // 预算随消息保留至发送完成或取消，出队不能绕过限制。
    pub(super) _budget: OwnedSemaphorePermit,
    pub(super) _total_budget: OwnedSemaphorePermit,
}

impl Sender {
    /// 逐步预留编码字节，避免先创建不受预算约束的完整 JSON。
    pub(super) fn send_serialized<T: serde::Serialize>(
        &self,
        payload: &T,
    ) -> Result<(), SendSerializedError> {
        if *self.disconnect.borrow() || self.tx.is_closed() {
            return Err(SendSerializedError::Queue(
                self.reject(SessionSendError::Closed),
            ));
        }
        let slot = self.tx.try_reserve().map_err(|error| {
            SendSerializedError::Queue(self.reject(match error {
                mpsc::error::TrySendError::Full(_) => SessionSendError::Full,
                mpsc::error::TrySendError::Closed(_) => SessionSendError::Closed,
            }))
        })?;
        let mut encoded = serialization::BudgetedJson::new(self)
            .map_err(|error| SendSerializedError::Queue(self.reject(error)))?;
        if let Err(error) = serde_json::to_writer(&mut encoded, payload) {
            return Err(match encoded.rejection() {
                Some(error) => SendSerializedError::Queue(self.reject(error)),
                None => SendSerializedError::Json(error),
            });
        }
        // 编码过程中网络写任务可能已退出，不能把消息继续交给失效连接。
        if *self.disconnect.borrow() || self.tx.is_closed() {
            return Err(SendSerializedError::Queue(
                self.reject(SessionSendError::Closed),
            ));
        }
        slot.send(encoded.into_message());
        Ok(())
    }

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
        let total_budget = self
            .total_budget
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| self.reject(SessionSendError::Full))?;
        self.tx
            .try_send(QueuedMessage {
                message,
                queued_at: tokio::time::Instant::now(),
                _budget: budget,
                _total_budget: total_budget,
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

#[cfg(test)]
pub(super) fn message_channel(
    capacity: usize,
    max_bytes: usize,
    disconnect: watch::Sender<bool>,
) -> (Sender, mpsc::Receiver<QueuedMessage>) {
    message_channel_with_budget(capacity, max_bytes, disconnect, runtime_budget())
}

pub(super) fn runtime_budget() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_TOTAL_BYTES))
}

pub(super) fn message_channel_with_budget(
    capacity: usize,
    max_bytes: usize,
    disconnect: watch::Sender<bool>,
    total_budget: Arc<Semaphore>,
) -> (Sender, mpsc::Receiver<QueuedMessage>) {
    let (tx, rx) = mpsc::channel(capacity);
    (
        Sender {
            tx,
            budget: Arc::new(Semaphore::new(max_bytes)),
            total_budget,
            disconnect,
        },
        rx,
    )
}

#[cfg(test)]
#[path = "tests/message_queue.rs"]
mod tests;
