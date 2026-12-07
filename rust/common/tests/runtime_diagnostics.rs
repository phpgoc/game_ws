use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex, mpsc::sync_channel},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use share_type_public::{GameId, Routes, WsResponseCode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use ws_common::{
    ClientRequest, Dispatch, GameHandler, GameSettings, RoomService, RuntimeConfig, SessionId,
    SharedGameState, run_room_runtime_until_stopped_with_ready, runtime_stop_channel,
};

#[derive(Clone)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Handler;

impl GameHandler for Handler {
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _rooms: &mut RoomService,
        _session: SessionId,
        _request: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_frames_log_bounded_diagnostics_without_values_and_allow_the_next_request() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&output);
    // This integration binary has one test. A global subscriber also captures
    // diagnostics emitted by the runtime's independently spawned tasks.
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || LogBuffer(Arc::clone(&writer)))
            .finish(),
    )
    .unwrap();

    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "runtime-diagnostics-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(60),
        },
        Handler,
        signal,
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .await
            .unwrap();
    let (mut client, _) = timeout(
        Duration::from_secs(5),
        connect_async(format!("ws://{}", stats.listen_addr())),
    )
    .await
    .unwrap()
    .unwrap();

    const SECRET: &str = "client-controlled-secret-must-stay-out-of-logs";
    let malformed = format!(
        "{{\"route\":\n\"{SECRET}{}\",\n\"data\":{{}}}}",
        "x".repeat(8 * 1024)
    );
    for frame in [
        Message::Text(malformed.into()),
        Message::Text("{\"route\":0,\"data\":!}".into()),
        Message::Text("{\"route\":0,\"data\":".into()),
        Message::Binary(SECRET.as_bytes().to_vec().into()),
    ] {
        client.send(frame).await.unwrap();
    }
    for _ in 0..20 {
        client
            .send(Message::Text("{\"route\":0,\"data\":!}".into()))
            .await
            .unwrap();
    }
    client
        .send(Message::Text(
            serde_json::json!({
                "route": Routes::JOIN as i32,
                "data": {"name": "owner", "password": "diagnostics-room", "game_id": GameId::LANDLORD as i32}
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    // The JOIN response is an ordered barrier: every malformed frame preceding
    // it must already have been processed on this same connection.
    let response = timeout(Duration::from_secs(5), async {
        loop {
            match client.next().await.expect("connection stays open").unwrap() {
                Message::Text(text) => {
                    break serde_json::from_str::<serde_json::Value>(&text).unwrap();
                }
                Message::Ping(_) | Message::Pong(_) => client.flush().await.unwrap(),
                frame => panic!("unexpected response: {frame:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(response["route"], Routes::JOIN as i32);
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);

    const TRANSPORT_SECRET: &[u8] = b"transport-secret:\xff";
    let mut raw = TcpStream::connect(stats.listen_addr()).await.unwrap();
    raw.write_all(
        b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    )
    .await
    .unwrap();
    let mut handshake = [0_u8; 512];
    let handshake_bytes = timeout(Duration::from_secs(5), raw.read(&mut handshake))
        .await
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&handshake[..handshake_bytes])
            .unwrap()
            .starts_with("HTTP/1.1 101")
    );
    let mask = [0x17, 0x28, 0x39, 0x4a];
    let mut frame = Vec::with_capacity(2 + 4 + TRANSPORT_SECRET.len());
    frame.extend_from_slice(&[0x81, 0x80 | TRANSPORT_SECRET.len() as u8]);
    frame.extend_from_slice(&mask);
    frame.extend(
        TRANSPORT_SECRET
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % mask.len()]),
    );
    raw.write_all(&frame).await.unwrap();
    for _ in 0..100 {
        if String::from_utf8_lossy(&output.lock().unwrap())
            .contains("connection reset, treating as disconnect")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        String::from_utf8_lossy(&output.lock().unwrap())
            .contains("connection reset, treating as disconnect")
    );
    drop(raw);

    stop.stop();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);

    let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    assert!(
        !logs.contains(SECRET),
        "malformed client values must not appear in server logs"
    );
    assert!(
        !logs.contains("transport-secret"),
        "transport errors must not expose invalid UTF-8 payloads"
    );
    assert!(
        logs.contains("transport_error=\"utf8\""),
        "the invalid UTF-8 frame must reach the transport error logger"
    );
    let diagnostics = logs
        .lines()
        .filter(|line| line.contains("invalid ws frame, ignored"))
        .collect::<Vec<_>>();
    assert_eq!(diagnostics.len(), 4);
    let suppressed = logs
        .lines()
        .filter(|line| line.contains("suppressed invalid ws frame diagnostics"))
        .collect::<Vec<_>>();
    assert_eq!(suppressed.len(), 1);
    assert!(suppressed[0].contains("suppressed=20"));
    assert!(suppressed[0].len() < 512);
    for diagnostic in &diagnostics {
        assert!(
            diagnostic.len() < 512,
            "frame diagnostics must stay bounded"
        );
        assert!(diagnostic.contains("lan_game_security"));
        assert!(diagnostic.contains("session_id="));
        assert!(diagnostic.contains("peer=127.0.0.1:"));
    }
    for category in ["Data", "Syntax", "Eof"] {
        let diagnostic = diagnostics
            .iter()
            .find(|line| line.contains(&format!("json_category={category}")))
            .expect("JSON error category is retained");
        assert!(diagnostic.contains("frame_error=\"json\""));
        assert!(diagnostic.contains("line="));
        assert!(diagnostic.contains("column="));
        if category == "Data" {
            assert!(diagnostic.contains("line=2 "));
        }
    }
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("frame_error=\"binary\""))
    );
}
