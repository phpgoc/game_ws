use std::time::Duration;

use super::message_queue::QueuedMessage;
use futures_util::{Sink, SinkExt};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

pub(super) async fn write_messages<S>(
    mut sink: S,
    mut receiver: mpsc::Receiver<QueuedMessage>,
    disconnect: watch::Sender<bool>,
    write_timeout: Duration,
) where
    S: Sink<Message> + Unpin,
{
    while let Some(QueuedMessage {
        message: frame,
        queued_at,
        _budget,
        _total_budget,
    }) = receiver.recv().await
    {
        // 排队和写出共用期限；恢复调度时不再向慢连接发送已过期的状态。
        let deadline = queued_at + write_timeout;
        let sent = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => false,
            result = sink.send(frame), if tokio::time::Instant::now() < deadline => result.is_ok(),
        };
        if !sent {
            tracing::debug!("websocket write failed or timed out");
            disconnect.send_replace(true);
            break;
        }
    }
}
