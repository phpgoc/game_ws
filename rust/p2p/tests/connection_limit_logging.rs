use std::{process::Command, time::Duration};

use futures_util::{SinkExt, StreamExt};
use p2p::{
    config::IceServiceConfig,
    runtime::{P2pRuntimeOptions, run_p2p_listener_until_stopped_with_options},
};
use serde_json::{Value, json};
use share_type_public::{P2pRoutes, WsResponseCode};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tracing_subscriber::util::SubscriberInitExt;

const TEST_NAME: &str = "connection_limit_logs_are_bounded_and_capacity_recovers";
const PROBE_ENV: &str = "P2P_TEST_CONNECTION_LIMIT_LOG_PROBE";
const EXCESS_CONNECTIONS: usize = 32;
const PRIVATE_MARKER: &str = "private-admission-room-player";

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn request(client: &mut Client, route: P2pRoutes, data: Value) -> Value {
    client
        .send(Message::Text(
            json!({"route": route as i32, "data": data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client
                .next()
                .await
                .expect("healthy connection remains open")
                .unwrap()
            {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["route"] == route as i32 {
                        return value;
                    }
                }
                Message::Ping(payload) => client.send(Message::Pong(payload)).await.unwrap(),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    })
    .await
    .expect("application response arrives")
}

async fn join(client: &mut Client) {
    let joined = request(
        client,
        P2pRoutes::JOIN,
        json!({"game": "quoridor", "room": PRIVATE_MARKER, "name": PRIVATE_MARKER}),
    )
    .await;
    assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
}

async fn probe() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "admission-logging-test-secret".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_p2p_listener_until_stopped_with_options(
        listener,
        ice,
        Duration::from_secs(30),
        Duration::from_secs(10),
        signal,
        Some(ready),
        P2pRuntimeOptions {
            max_connections: 1,
            ..Default::default()
        },
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(3)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{address}");
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    join(&mut healthy).await;

    futures_util::future::join_all((0..EXCESS_CONNECTIONS).map(|_| async {
        let mut excess = TcpStream::connect(address).await.unwrap();
        let read = tokio::time::timeout(Duration::from_secs(3), excess.read(&mut [0]))
            .await
            .expect("excess connection is rejected promptly")
            .unwrap();
        assert_eq!(
            read, 0,
            "no WebSocket handshake is allocated beyond capacity"
        );
    }))
    .await;
    assert_eq!(stats.client_count(), 1);
    assert_eq!(stats.room_count().await, 1);
    let left = request(&mut healthy, P2pRoutes::LEAVE, json!({})).await;
    assert_eq!(left["code"], WsResponseCode::OK as i32);
    join(&mut healthy).await;
    healthy.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while stats.client_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("disconnected peer releases its connection slot");
    assert_eq!(stats.room_count().await, 0);
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement).await;
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
}

#[test]
fn connection_limit_logs_are_bounded_and_capacity_recovers() {
    if std::env::var(PROBE_ENV).as_deref() == Ok("emit") {
        let _guard = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
            .with_writer(std::io::stderr)
            .finish()
            .set_default();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(probe());
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(PROBE_ENV, "emit")
        .output()
        .unwrap();
    let logs = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "WebSocket admission probe failed: {logs}"
    );
    assert!(!logs.contains(PRIVATE_MARKER));
    assert!(!logs.contains("admission-logging-test-secret"));
    assert!(
        logs.len() < 4096,
        "admission diagnostics must remain bounded: {logs}"
    );
    let summaries: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("P2P connection limit reached"))
        .collect();
    assert!(
        !summaries.is_empty(),
        "connection rejection must be diagnosable: {logs}"
    );
    let rejected: u64 = summaries
        .iter()
        .map(|line| {
            let count = line
                .split_once("rejected_connections=")
                .or_else(|| line.split_once("rejected "))
                .expect("summary reports the number of rejected connections")
                .1;
            count
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u64>()
                .unwrap()
        })
        .sum();
    assert_eq!(
        rejected, EXCESS_CONNECTIONS as u64,
        "all rejections are accounted for: {logs}"
    );
}
