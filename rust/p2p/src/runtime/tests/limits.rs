use super::*;
use tokio_tungstenite::tungstenite::protocol::frame::{
    Frame,
    coding::{Data, OpCode},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[path = "limits/rate_limit.rs"]
mod rate_limit;

struct Runtime {
    address: SocketAddr,
    stop: watch::Sender<bool>,
    stats: P2pRuntimeStats,
    task: tokio::task::JoinHandle<anyhow::Result<P2pRuntimeStats>>,
}

impl Runtime {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, signal) = watch::channel(false);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let ice = IceServiceConfig::new(
            vec!["stun:stun.example.test:3478".into()],
            vec!["turn:turn.example.test:3478?transport=udp".into()],
            "limits-test-secret".into(),
            600,
        )
        .unwrap();
        let task = tokio::spawn(run_p2p_listener_until_stopped(
            listener,
            ice,
            Duration::from_secs(60),
            Duration::from_secs(60),
            signal,
            Some(ready_tx),
        ));
        let stats = tokio::task::spawn_blocking(move || {
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        Self {
            address,
            stop,
            stats,
            task,
        }
    }

    async fn connect(&self, name: &str) -> Client {
        let (mut client, _) = connect_async(format!("ws://{}", self.address))
            .await
            .unwrap();
        send(
            &mut client,
            serde_json::json!({
                "route": P2pRoutes::JOIN as i32,
                "data": {"game": "quoridor", "room": "limits-room", "name": name},
            }),
        )
        .await;
        let response = receive(&mut client, |value| {
            value["route"] == P2pRoutes::JOIN as i32
        })
        .await;
        assert_eq!(response["code"], WsResponseCode::JOINED as i32);
        client
    }

    async fn finish(self) {
        self.stop.send(true).unwrap();
        let stats = tokio::time::timeout(Duration::from_secs(2), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stats.client_count(), 0);
        assert_eq!(stats.room_count().await, 0);
    }
}

async fn send(client: &mut Client, value: Value) {
    client
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn receive(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if predicate(&value) {
                    return value;
                }
            }
        }
    })
    .await
    .expect("response or event before deadline")
}

#[tokio::test]
async fn incomplete_handshake_expires_without_stopping_the_listener() {
    let runtime = Runtime::start().await;
    let client = TcpStream::connect(runtime.address).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        client.readable().await.unwrap();
        assert_eq!(client.try_read(&mut [0]).unwrap(), 0);
        while runtime.stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if result.is_ok() {
        let mut healthy = runtime.connect("healthy").await;
        healthy.close(None).await.unwrap();
    }
    runtime.finish().await;
    result.expect("incomplete handshake must expire after ten seconds");
}

#[tokio::test]
async fn oversized_message_disconnects_sender_and_releases_its_seat() {
    assert_oversized_message_disconnects_sender(false).await;
}

#[tokio::test]
async fn fragmented_message_exceeding_total_limit_disconnects_sender() {
    assert_oversized_message_disconnects_sender(true).await;
}

async fn fragmented_send(client: &mut Client, text: String) {
    let count = text.len().div_ceil(512 * 1024);
    for (index, chunk) in text.as_bytes().chunks(512 * 1024).enumerate() {
        let opcode = if index == 0 {
            Data::Text
        } else {
            Data::Continue
        };
        if client
            .send(Message::Frame(Frame::message(
                chunk.to_vec(),
                OpCode::Data(opcode),
                index + 1 == count,
            )))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn assert_oversized_message_disconnects_sender(fragmented: bool) {
    let runtime = Runtime::start().await;
    let mut sender = runtime.connect("oversized").await;
    let mut peer = runtime.connect("peer").await;
    // 2 MiB 为信令 envelope 上限；大于合法 SDP 转义后的最坏情况。
    let value =
        serde_json::json!({"route": 5901, "data": {"padding": "x".repeat(2 * 1024 * 1024)}});
    if fragmented {
        fragmented_send(&mut sender, value.to_string()).await;
    } else {
        let _ = sender.send(Message::Text(value.to_string().into())).await;
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if disconnected.is_ok() {
        let left = receive(&mut peer, |value| {
            value["code"] == P2pWsCode::PEER_LEFT as i32
        })
        .await;
        assert_eq!(left["data"]["peer_position"], 0);
        let mut replacement = runtime.connect("replacement").await;
        send(
            &mut replacement,
            serde_json::json!({"route": 5902, "data": {}}),
        )
        .await;
        let response = receive(&mut replacement, |value| value["route"] == 5902).await;
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
        replacement.close(None).await.unwrap();
    }
    runtime.finish().await;
    disconnected.expect("oversized envelope must disconnect only the offending peer");
}

#[tokio::test]
async fn maximum_sdp_survives_worst_case_json_escaping_and_is_forwarded_intact() {
    assert_maximum_sdp_is_forwarded(false).await;
}

#[tokio::test]
async fn fragmented_maximum_sdp_is_forwarded_intact() {
    assert_maximum_sdp_is_forwarded(true).await;
}

async fn assert_maximum_sdp_is_forwarded(fragmented: bool) {
    let runtime = Runtime::start().await;
    let mut sender = runtime.connect("sender").await;
    let mut receiver = runtime.connect("receiver").await;
    // 每个控制字符占 1 个原始字节，但在 JSON 中展开为 6 字节。
    let sdp = "\u{0001}".repeat(MAX_SDP_BYTES);
    let request = serde_json::json!({
        "route": P2pRoutes::SIGNAL as i32,
        "data": {"target_position": 1, "kind": P2pSignalKind::OFFER as i32, "sdp": sdp},
    });
    assert!(request.to_string().len() > MAX_SDP_BYTES * 6);
    if fragmented {
        fragmented_send(&mut sender, request.to_string()).await;
    } else {
        send(&mut sender, request).await;
    }
    let signal = receive(&mut receiver, |value| {
        value["code"] == P2pWsCode::SIGNAL as i32
    })
    .await;
    assert_eq!(signal["data"]["sdp"].as_str(), Some(sdp.as_str()));
    runtime.finish().await;
}

#[tokio::test]
async fn message_at_exact_limit_is_accepted() {
    let runtime = Runtime::start().await;
    let mut client = runtime.connect("boundary").await;
    let mut request = serde_json::json!({"route": 5901, "data": {"padding": ""}});
    let overhead = request.to_string().len();
    request["data"]["padding"] = Value::String("x".repeat(MAX_SIGNALING_MESSAGE_BYTES - overhead));
    assert_eq!(request.to_string().len(), MAX_SIGNALING_MESSAGE_BYTES);
    send(&mut client, request).await;
    let response = receive(&mut client, |value| value["route"] == 5901).await;
    assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    assert_eq!(runtime.stats.client_count(), 1);
    runtime.finish().await;
}
