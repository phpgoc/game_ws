use std::{process::Command, time::Duration};

use futures_util::{SinkExt, StreamExt};
use p2p::{config::IceServiceConfig, runtime::run_p2p_listener_until_stopped};
use serde_json::{Value, json};
use share_type_public::{P2pRoutes, P2pWsCode, WsResponseCode};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tracing_subscriber::util::SubscriberInitExt;

const TEST_NAME: &str = "invalid_frame_logs_are_bounded_and_clients_can_continue";
const PROBE_ENV: &str = "P2P_TEST_INVALID_FRAME_LOG_PROBE";
const PRIVATE_MARKER: &str = "simulated-private-frame-content";

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn receive(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client
                .next()
                .await
                .expect("connection remains open")
                .unwrap()
            {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if predicate(&value) {
                        return value;
                    }
                }
                Message::Ping(payload) => client.send(Message::Pong(payload)).await.unwrap(),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    })
    .await
    .expect("expected response arrives")
}

async fn send_invalid_frames_then_join(client: &mut Client, name: &str) {
    let private = format!("{PRIVATE_MARKER}\nforged-log-line\n").repeat(128);
    for _ in 0..6 {
        client
            .send(Message::Binary(private.as_bytes().to_vec().into()))
            .await
            .unwrap();
        client
            .send(Message::Text(
                json!({"route":private,"data":{}}).to_string().into(),
            ))
            .await
            .unwrap();
        let error = receive(client, |value| value["route"] == 0).await;
        assert_eq!(error["code"], WsResponseCode::ERROR_FORMAT as i32);
    }
    client
        .send(Message::Text(
            json!({
                "route":P2pRoutes::JOIN as i32,
                "data":{"game":"quoridor","room":"frame-logging","name":name,"request_id":name},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let joined = receive(client, |value| value["route"] == P2pRoutes::JOIN as i32).await;
    assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
    assert_eq!(joined["request_id"], name);
}

async fn probe() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "frame-logging-test-secret".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let server = tokio::spawn(run_p2p_listener_until_stopped(
        listener,
        ice,
        Duration::from_secs(10),
        Duration::from_secs(1),
        signal,
        None,
    ));
    let url = format!("ws://{address}");
    let (mut first, _) = connect_async(&url).await.unwrap();
    let (mut second, _) = connect_async(&url).await.unwrap();
    send_invalid_frames_then_join(&mut first, "first").await;
    send_invalid_frames_then_join(&mut second, "second").await;
    receive(&mut first, |value| {
        value["code"] == P2pWsCode::PEER_STATE as i32
    })
    .await;
    first
        .send(Message::Text(
            json!({
                "route":P2pRoutes::SIGNAL as i32,
                "data":{"target_position":1,"kind":0,"sdp":"v=0\r\n","request_id":"offer"},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let accepted = receive(&mut first, |value| {
        value["route"] == P2pRoutes::SIGNAL as i32
    })
    .await;
    assert_eq!(accepted["code"], WsResponseCode::OK as i32);
    assert_eq!(accepted["request_id"], "offer");
    let offer = receive(&mut second, |value| {
        value["code"] == P2pWsCode::SIGNAL as i32
    })
    .await;
    assert_eq!(offer["data"]["sdp"], "v=0\r\n");
    assert!(offer.get("request_id").is_none());
    first.close(None).await.unwrap();
    receive(&mut second, |value| {
        value["code"] == P2pWsCode::PEER_LEFT as i32
    })
    .await;
    stop.send(true).unwrap();
    let stats = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
}

#[test]
fn invalid_frame_logs_are_bounded_and_clients_can_continue() {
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
    assert!(output.status.success(), "WebSocket probe failed: {logs}");
    assert!(!logs.contains(PRIVATE_MARKER));
    assert!(!logs.contains("forged-log-line"));
    assert!(logs.len() < 4096, "diagnostics must remain bounded");
    let samples: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("invalid P2P websocket frame") && !line.contains("suppressed"))
        .collect();
    assert_eq!(
        samples.len(),
        8,
        "two connections must each receive four diagnostic samples: {logs}"
    );
    assert_eq!(
        samples
            .iter()
            .filter(|line| line.contains("binary"))
            .count(),
        4
    );
    assert_eq!(
        samples.iter().filter(|line| line.contains("json")).count(),
        4
    );
    let summaries: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("suppressed"))
        .collect();
    assert_eq!(
        summaries.len(),
        2,
        "each connection must report its remaining errors: {logs}"
    );
    for summary in summaries {
        assert!(
            summary.contains("suppressed=8") || summary.contains("suppressed 8"),
            "missing suppressed count: {summary}"
        );
        assert!(summary.contains("127.0.0.1:"));
    }
}
