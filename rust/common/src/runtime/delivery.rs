use std::collections::HashMap;

use super::{SessionQueue, SessionSender, SessionSenders, message_queue::SendSerializedError};
use crate::{Dispatch, OutboundPayload, to_text_message};

impl SessionSender {
    fn send_payload(&self, payload: &OutboundPayload) -> Result<(), SendSerializedError> {
        match &self.tx {
            SessionQueue::Budgeted(sender) => sender.send_serialized(payload),
            SessionQueue::Direct(_) => {
                let frame = to_text_message(payload).map_err(|error| match error {
                    crate::TransportError::Json(error) => SendSerializedError::Json(error),
                    crate::TransportError::BinaryFrame => unreachable!("encoding only emits text"),
                })?;
                self.send(frame).map_err(SendSerializedError::Queue)
            }
        }
    }
}

/// 按接收者顺序发送业务消息，编码、排队和在途写入共用发送字节预算。
/// 调用方应持有房间服务锁，保证状态提交与事件入队的顺序。
pub async fn deliver_dispatch(dispatch: Dispatch, senders: &SessionSenders) -> anyhow::Result<()> {
    if dispatch.messages.is_empty() {
        return Ok(());
    }
    let mut recipients = HashMap::new();
    {
        let senders = senders.lock().await;
        for delivery in &dispatch.messages {
            if let Some(sender) = senders.get(&delivery.recipient) {
                recipients
                    .entry(delivery.recipient)
                    .or_insert_with(|| sender.clone());
            }
        }
    }
    // 不预先编码整批消息，也不在序列化期间持有全服发送器锁。
    // 单个接收者背压后跳过该批余下消息，继续按顺序发送给其他接收者。
    for delivery in dispatch.messages {
        let Some(sender) = recipients.get(&delivery.recipient) else {
            continue;
        };
        match sender.send_payload(&delivery.payload) {
            Ok(()) => {}
            Err(SendSerializedError::Queue(error)) => {
                recipients.remove(&delivery.recipient);
                tracing::warn!(
                    recipient = delivery.recipient,
                    ?error,
                    "outbound queue rejected frame"
                );
            }
            Err(SendSerializedError::Json(error)) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/delivery.rs"]
mod tests;
