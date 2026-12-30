use std::time::Duration;

use super::message_queue::QueuedMessage;
use futures_util::{Sink, SinkExt};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

pub(super) async fn write_messages<S>(
    mut sink: S,
    mut receiver: mpsc::Receiver<QueuedMessage>,
    disconnect: watch::Sender<bool>,
    timeout: Duration,
) where
    S: Sink<Message> + Unpin,
{
    while let Some(QueuedMessage {
        message,
        queued_at,
        _budget,
    }) = receiver.recv().await
    {
        // 排队和写出共用期限；恢复调度时不再向慢连接发送已过期的信令。
        let deadline = queued_at + timeout;
        let sent = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => false,
            result = sink.send(message), if tokio::time::Instant::now() < deadline => result.is_ok(),
        };
        if !sent {
            #[cfg(feature = "official")]
            tracing::debug!("p2p websocket write failed or timed out");
            disconnect.send_replace(true);
            break;
        }
    }
}
