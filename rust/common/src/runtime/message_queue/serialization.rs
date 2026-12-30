use std::io::{self, Write};

use tokio::sync::OwnedSemaphorePermit;
use tokio_tungstenite::tungstenite::Message;

use super::{QueuedMessage, Sender, SessionSendError};

#[derive(Debug, thiserror::Error)]
pub(crate) enum SendSerializedError {
    #[error("outbound queue rejected serialized message: {0:?}")]
    Queue(SessionSendError),
    #[error("outbound JSON encoding failed: {0}")]
    Json(#[from] serde_json::Error),
}

pub(super) struct BudgetedJson<'a> {
    sender: &'a Sender,
    bytes: Vec<u8>,
    budget: OwnedSemaphorePermit,
    total_budget: OwnedSemaphorePermit,
    rejection: Option<SessionSendError>,
}

impl<'a> BudgetedJson<'a> {
    pub(super) fn new(sender: &'a Sender) -> Result<Self, SessionSendError> {
        let budget = sender
            .budget
            .clone()
            .try_acquire_many_owned(0)
            .map_err(|_| SessionSendError::Full)?;
        let total_budget = sender
            .total_budget
            .clone()
            .try_acquire_many_owned(0)
            .map_err(|_| SessionSendError::Full)?;
        Ok(Self {
            sender,
            bytes: Vec::new(),
            budget,
            total_budget,
            rejection: None,
        })
    }

    pub(super) fn rejection(&self) -> Option<SessionSendError> {
        self.rejection
    }

    pub(super) fn into_message(self) -> QueuedMessage {
        QueuedMessage {
            // serde_json 的 writer 只生成 UTF-8；不复制已经计入预算的缓冲区。
            message: Message::Text(String::from_utf8(self.bytes).expect("JSON is UTF-8").into()),
            queued_at: tokio::time::Instant::now(),
            _budget: self.budget,
            _total_budget: self.total_budget,
        }
    }

    fn reserve(&mut self, count: usize) -> Result<(), SessionSendError> {
        if *self.sender.disconnect.borrow() {
            return Err(SessionSendError::Closed);
        }
        let count = u32::try_from(count).map_err(|_| SessionSendError::Full)?;
        let budget = self
            .sender
            .budget
            .clone()
            .try_acquire_many_owned(count)
            .map_err(|_| SessionSendError::Full)?;
        let total_budget = self
            .sender
            .total_budget
            .clone()
            .try_acquire_many_owned(count)
            .map_err(|_| SessionSendError::Full)?;
        self.budget.merge(budget);
        self.total_budget.merge(total_budget);
        Ok(())
    }
}

impl Write for BudgetedJson<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Err(error) = self.reserve(bytes.len()) {
            self.rejection = Some(error);
            return Err(io::Error::other("outbound JSON byte budget exhausted"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
