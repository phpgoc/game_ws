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
    while let Some(QueuedMessage { message, _budget }) = receiver.recv().await {
        if !matches!(
            tokio::time::timeout(timeout, sink.send(message)).await,
            Ok(Ok(()))
        ) {
            #[cfg(feature = "official")]
            tracing::debug!("p2p websocket write failed or timed out");
            disconnect.send_replace(true);
            break;
        }
    }
}
