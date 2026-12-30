use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use super::request_deadline::RequestDeadline;

const MAX_RUNTIME_BYTES: usize = 64 * 1024 * 1024;

pub(super) struct RuntimeBudgets {
    pub(super) inbound: Arc<Semaphore>,
    pub(super) inbound_transport: Arc<Semaphore>,
    pub(super) outbound: Arc<Semaphore>,
}

impl Default for RuntimeBudgets {
    fn default() -> Self {
        Self {
            inbound: Arc::new(Semaphore::new(MAX_RUNTIME_BYTES)),
            inbound_transport: Arc::new(Semaphore::new(MAX_RUNTIME_BYTES)),
            outbound: Arc::new(Semaphore::new(MAX_RUNTIME_BYTES)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SendError {
    Full,
    Closed,
}

#[derive(Clone)]
pub(super) struct Sender {
    tx: mpsc::Sender<QueuedMessage>,
    budget: Arc<Semaphore>,
    runtime_budget: Option<Arc<Semaphore>>,
    disconnect: watch::Sender<bool>,
    stop_signal: Option<watch::Receiver<bool>>,
    request_deadline: Option<RequestDeadline>,
}

pub(super) struct QueuedMessage {
    pub(super) message: Message,
    pub(super) queued_at: tokio::time::Instant,
    // 收发两侧均持有预算直到当前请求/写入完成或取消，出队不能提前归还。
    pub(super) _budget: BytePermit,
}

pub(super) struct BytePermit {
    _connection: OwnedSemaphorePermit,
    _runtime: Option<OwnedSemaphorePermit>,
    _transport: Option<OwnedSemaphorePermit>,
}

impl Sender {
    pub(super) fn with_request_deadline(mut self, deadline: Option<RequestDeadline>) -> Self {
        self.request_deadline = deadline;
        self
    }

    pub(super) fn with_stop_signal(mut self, signal: watch::Receiver<bool>) -> Self {
        self.stop_signal = Some(signal);
        self
    }

    pub(super) fn with_runtime_budget(mut self, budget: Arc<Semaphore>) -> Self {
        self.runtime_budget = Some(budget);
        self
    }

    pub(super) fn is_closed(&self) -> bool {
        *self.disconnect.borrow() || self.tx.is_closed()
    }

    /// 取消后不再开始或提交请求；已提交的通知仍通过原发送路径按序入队。
    pub(super) fn can_process_requests(&self) -> bool {
        !self.is_closed()
            && !self.request_deadline.is_some_and(RequestDeadline::expired)
            && self
                .stop_signal
                .as_ref()
                .is_none_or(|signal| !*signal.borrow() && signal.has_changed().is_ok())
    }

    pub(super) fn send(&self, message: Message) -> Result<(), SendError> {
        self.send_with_transport_budget(message, None)
    }

    pub(super) fn send_with_transport_budget(
        &self,
        message: Message,
        transport_budget: Option<OwnedSemaphorePermit>,
    ) -> Result<(), SendError> {
        if *self.disconnect.borrow() {
            return Err(SendError::Closed);
        }
        let bytes = u32::try_from(message.len()).map_err(|_| self.reject(SendError::Full))?;
        let budget = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| self.reject(SendError::Full))?;
        let runtime_budget = match &self.runtime_budget {
            Some(budget) => Some(
                budget
                    .clone()
                    .try_acquire_many_owned(bytes)
                    .map_err(|_| self.reject(SendError::Full))?,
            ),
            None => None,
        };
        self.tx
            .try_send(QueuedMessage {
                message,
                queued_at: tokio::time::Instant::now(),
                _budget: BytePermit {
                    _connection: budget,
                    _runtime: runtime_budget,
                    _transport: transport_budget,
                },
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
            runtime_budget: None,
            disconnect,
            stop_signal: None,
            request_deadline: None,
        },
        rx,
    )
}

#[cfg(test)]
#[path = "tests/outbound.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/runtime_budget.rs"]
mod runtime_budget_tests;
