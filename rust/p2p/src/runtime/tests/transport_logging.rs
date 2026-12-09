use super::*;
use std::{io::Write, sync::Mutex as StdMutex};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    },
};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone)]
struct LogBuffer(Arc<StdMutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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
    .expect("peer receives response before deadline")
}

async fn join(address: SocketAddr, name: &str) -> Client {
    let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
    client
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::JOIN as i32,
                "data": {"game":"quoridor", "room":"logging-room", "name":name},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let response = receive(&mut client, |value| {
        value["route"] == P2pRoutes::JOIN as i32
    })
    .await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    client
}

#[tokio::test]
async fn fragmented_utf8_errors_log_only_category_and_release_the_peer_seat() {
    let logs = Arc::new(StdMutex::new(Vec::new()));
    let output = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || LogBuffer(Arc::clone(&output)))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "logging-test-secret".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_p2p_listener_until_stopped(
        listener,
        ice,
        Duration::from_secs(60),
        Duration::from_secs(20),
        signal,
        Some(ready),
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let mut healthy = join(address, "healthy").await;
    let mut invalid = join(address, "invalid").await;
    let mut payload = "simulated-client-secret\n".repeat(100).into_bytes();
    // 分片消息结束时仍缺一个 UTF-8 字节；依赖错误会带上 Incomplete 的原始尾字节。
    payload.extend_from_slice(&[0xf0, 0x9f, 0x92]);
    invalid
        .send(Message::Frame(Frame::message(
            payload,
            OpCode::Data(Data::Text),
            false,
        )))
        .await
        .unwrap();
    invalid
        .send(Message::Frame(Frame::message(
            Vec::new(),
            OpCode::Data(Data::Continue),
            true,
        )))
        .await
        .unwrap();

    receive(&mut healthy, |value| {
        value["code"] == P2pWsCode::PEER_LEFT as i32
    })
    .await;
    assert_eq!(stats.state.lock().await.memberships.len(), 1);
    let _replacement = join(address, "replacement").await;
    assert_eq!(stats.state.lock().await.memberships.len(), 2);
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);

    let output = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        output.contains("p2p websocket read failed"),
        "read error must remain diagnosable"
    );
    assert!(
        !output.contains("Incomplete {"),
        "raw decoder state must not enter runtime logs"
    );
    assert!(
        !output.contains("240, 159, 146"),
        "raw client bytes must not enter runtime logs"
    );
    assert!(!output.contains("simulated-client-secret"));
    assert!(output.contains("transport_error") && output.contains("utf8"));
    assert!(
        output.len() < 4096,
        "error diagnostics must have bounded size"
    );
}
