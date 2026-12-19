use super::*;
use crate::runtime::outbound::write_messages;
use crate::runtime::runtime_session_sender_channel as session_sender_channel;
use futures_util::{Sink, SinkExt, StreamExt};
use std::{
    io,
    pin::Pin,
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

#[derive(Clone, Copy)]
enum Behavior {
    Healthy,
    PendingReady,
    PendingFlush,
    ErrorReady,
    ErrorSend,
    ErrorFlush,
}

struct TestSink {
    behavior: Behavior,
    frames: Arc<StdMutex<Vec<Message>>>,
    dropped: Arc<AtomicBool>,
}

impl Drop for TestSink {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl Sink<Message> for TestSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.behavior {
            Behavior::PendingReady => Poll::Pending,
            Behavior::ErrorReady => Poll::Ready(Err(io::Error::other("ready failure"))),
            _ => Poll::Ready(Ok(())),
        }
    }

    fn start_send(self: Pin<&mut Self>, frame: Message) -> Result<(), Self::Error> {
        if matches!(self.behavior, Behavior::ErrorSend) {
            return Err(io::Error::other("write failure"));
        }
        self.frames.lock().unwrap().push(frame);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.behavior {
            Behavior::PendingFlush => Poll::Pending,
            Behavior::ErrorFlush => Poll::Ready(Err(io::Error::other("flush failure"))),
            _ => Poll::Ready(Ok(())),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }
}

async fn assert_failed_writer(behavior: Behavior, expected_written: usize) {
    let (sender, receiver, disconnected) = session_sender_channel(4);
    sender.send(Message::Text("first".into())).unwrap();
    sender.send(Message::Text("second".into())).unwrap();
    let frames = Arc::new(StdMutex::new(Vec::new()));
    let dropped = Arc::new(AtomicBool::new(false));
    let result = tokio::time::timeout(
        Duration::from_millis(500),
        write_messages(
            TestSink {
                behavior,
                frames: Arc::clone(&frames),
                dropped: Arc::clone(&dropped),
            },
            receiver,
            sender.disconnect.clone(),
            Duration::from_millis(25),
        ),
    )
    .await;
    assert!(
        result.is_ok(),
        "a stalled write must respect the configured deadline"
    );
    assert!(
        *disconnected.borrow(),
        "writer failure must disconnect the session"
    );
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(frames.lock().unwrap().len(), expected_written);
    assert_eq!(
        sender.send(Message::Text("after failure".into())),
        Err(SessionSendError::Closed)
    );
}

#[tokio::test]
async fn stalled_write_readiness_times_out_and_disconnects() {
    assert_failed_writer(Behavior::PendingReady, 0).await;
}

#[tokio::test]
async fn stalled_flush_times_out_and_disconnects() {
    assert_failed_writer(Behavior::PendingFlush, 1).await;
}

#[tokio::test]
async fn write_errors_disconnect_without_sending_later_frames() {
    for (behavior, written) in [
        (Behavior::ErrorReady, 0),
        (Behavior::ErrorSend, 0),
        (Behavior::ErrorFlush, 1),
    ] {
        assert_failed_writer(behavior, written).await;
    }
}

#[tokio::test]
async fn healthy_writer_preserves_fifo_without_disconnect() {
    let (sender, receiver, disconnected) = session_sender_channel(4);
    let disconnect = sender.disconnect.clone();
    let expected = vec![
        Message::Text("first".into()),
        Message::Text("second".into()),
    ];
    for frame in &expected {
        sender.send(frame.clone()).unwrap();
    }
    drop(sender);
    let frames = Arc::new(StdMutex::new(Vec::new()));
    let dropped = Arc::new(AtomicBool::new(false));
    write_messages(
        TestSink {
            behavior: Behavior::Healthy,
            frames: Arc::clone(&frames),
            dropped: Arc::clone(&dropped),
        },
        receiver,
        disconnect,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(*frames.lock().unwrap(), expected);
    assert!(!*disconnected.borrow());
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn blocked_websocket_transport_times_out_without_waiting_for_queue_overflow() {
    use tokio::io::AsyncReadExt;
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    let (transport, mut client) = tokio::io::duplex(64);
    let websocket = WebSocketStream::from_raw_socket(transport, Role::Server, None).await;
    let (sink, source) = websocket.split();
    let (sender, receiver, disconnected) = session_sender_channel(4);
    // One message exceeds the transport buffer; the queue remains below capacity.
    sender.send(Message::Text("x".repeat(1024).into())).unwrap();
    let disconnect = sender.disconnect.clone();
    let result = tokio::time::timeout(
        Duration::from_millis(500),
        write_messages(sink, receiver, disconnect, Duration::from_millis(25)),
    )
    .await;
    assert!(
        result.is_ok(),
        "blocked WebSocket flush must have a deadline"
    );
    assert!(*disconnected.borrow());
    assert_eq!(
        sender.send(Message::Text("after timeout".into())),
        Err(SessionSendError::Closed)
    );
    drop(source);
    let mut remaining = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut remaining))
        .await
        .expect("dropping both halves releases the transport")
        .unwrap();
    assert!(remaining.len() <= 64);
}

#[tokio::test]
async fn cancelling_stalled_writer_drops_sink_and_closes_its_queue() {
    let (sender, receiver, disconnected) = session_sender_channel(4);
    sender.send(Message::Text("first".into())).unwrap();
    let frames = Arc::new(StdMutex::new(Vec::new()));
    let dropped = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(write_messages(
        TestSink {
            behavior: Behavior::PendingFlush,
            frames: Arc::clone(&frames),
            dropped: Arc::clone(&dropped),
        },
        receiver,
        sender.disconnect.clone(),
        Duration::from_secs(60),
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        while frames.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(dropped.load(Ordering::SeqCst));
    assert!(!*disconnected.borrow());
    assert_eq!(
        sender.send(Message::Text("after cancellation".into())),
        Err(SessionSendError::Closed)
    );
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "Windows may accept the single 4 MiB frame into the TCP receive buffer"
)]
async fn write_timeout_cleans_session_and_keeps_listener_available_for_rejoin() {
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

    async fn join(
        client: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
        rejoin_token: Option<&str>,
    ) -> String {
        let route = share_type_public::Routes::JOIN as i32;
        let mut data = serde_json::json!({
            "name": "owner", "password": "write-timeout-room",
            "game_id": GameId::LANDLORD as i32,
        });
        if let Some(rejoin_token) = rejoin_token {
            data["rejoin_token"] = Value::String(rejoin_token.to_owned());
        }
        client
            .send(Message::Text(
                serde_json::json!({
                    "route": route,
                    "data": data,
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                    let response: Value = serde_json::from_str(&text).unwrap();
                    if response["route"] == route {
                        assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                        return response["data"]["rejoin_token"]
                            .as_str()
                            .expect("rejoin token")
                            .to_owned();
                    }
                }
            }
        })
        .await
        .expect("JOIN response arrives")
    }

    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "write-timeout-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        DefaultHookHandler,
        signal,
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut slow, _) = connect_async(&url).await.unwrap();
    let rejoin_token = join(&mut slow, None).await;
    let sender = stats.senders.lock().await.values().next().unwrap().clone();
    // Keep the client alive without polling reads. A single frame fills TCP
    // buffers while staying below the outbound queue's message count limit.
    sender
        .send(Message::Text("x".repeat(4 * 1024 * 1024).into()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while stats.client_count().await != 0 {
            tokio::task::yield_now().await;
        }
        loop {
            let room = stats.room_services[0].lock().await;
            if room.connected_session_ids("write-timeout-room").is_empty() {
                let common = room.room_common_state("write-timeout-room").unwrap();
                assert!(common.lock().unwrap().is_disconnected(0));
                break;
            }
            drop(room);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("write deadline cleans the session before the 60-second idle timeout");
    assert_eq!(
        sender.send(Message::Text("after timeout".into())),
        Err(SessionSendError::Closed)
    );
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, Some(&rejoin_token)).await;
    assert_eq!(stats.client_count().await, 1);
    assert_eq!(stats.room_count().await, 1);
    stop.stop();
    let stopped = tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
    drop(slow);
    drop(replacement);
}

#[tokio::test]
async fn oversized_payload_disconnects_only_its_session_before_frame_count_limit() {
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

    async fn join(
        client: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
        name: &str,
        rejoin_token: Option<&str>,
    ) -> String {
        let route = share_type_public::Routes::JOIN as i32;
        let mut data = serde_json::json!({
            "name": name, "password": "byte-overflow-room",
            "game_id": GameId::LANDLORD as i32,
        });
        if let Some(rejoin_token) = rejoin_token {
            data["rejoin_token"] = Value::String(rejoin_token.to_owned());
        }
        client
            .send(Message::Text(
                serde_json::json!({
                    "route": route,
                    "data": data,
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                    let response: Value = serde_json::from_str(&text).unwrap();
                    if response["route"] == route {
                        assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                        return response["data"]["rejoin_token"]
                            .as_str()
                            .expect("rejoin token")
                            .to_owned();
                    }
                }
            }
        })
        .await
        .expect("JOIN response arrives")
    }

    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "outbound-bytes-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        DefaultHookHandler,
        signal,
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut first, _) = connect_async(&url).await.unwrap();
    let rejoin_token = join(&mut first, "owner", None).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count().await != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let sender = stats.senders.lock().await.values().next().unwrap().clone();
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    join(&mut healthy, "peer", None).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        sender.send(Message::Text("x".repeat(4 * 1024 * 1024 + 1).into())),
        Err(SessionSendError::Full),
        "one oversized payload must exceed the byte budget before the queue is full"
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while stats.client_count().await != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("byte overflow cleans only the overflowing session");
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let room = stats.room_services[0].lock().await;
            if room.connected_session_ids("byte-overflow-room").len() == 1 {
                let common = room.room_common_state("byte-overflow-room").unwrap();
                let common = common.lock().unwrap();
                assert!(common.is_disconnected(0));
                assert!(!common.is_disconnected(1));
                break;
            }
            drop(room);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("overflow preserves the peer and marks only the owner disconnected");
    assert_eq!(
        sender.send(Message::Text("after overflow".into())),
        Err(SessionSendError::Closed)
    );
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "owner", Some(&rejoin_token)).await;
    assert_eq!(stats.client_count().await, 2);
    assert_eq!(stats.room_count().await, 1);
    stop.stop();
    let stopped = tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
}
