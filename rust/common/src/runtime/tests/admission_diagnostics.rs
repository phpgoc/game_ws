use super::*;
use crate::runtime::{MAX_CONNECTIONS, run_room_runtime_until_stopped_with_ready};
use futures_util::{SinkExt, StreamExt};
use std::{io::Write, sync::Mutex as StdMutex, time::Duration};
use tokio::io::AsyncReadExt;
use tokio_tungstenite::connect_async;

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

#[tokio::test]
async fn connection_limit_keeps_existing_client_usable_and_flushes_rejection_counts() {
    const REJECTED: usize = 8;
    let logs = Arc::new(StdMutex::new(Vec::new()));
    let output = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || LogBuffer(Arc::clone(&output)))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "admission-diagnostic-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(20),
        },
        DefaultHookHandler,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let address = stats.listen_addr();
    let (mut existing, _) = connect_async(format!("ws://{address}")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("existing client registers after handshake");

    // 预留生产上限的其余名额，通过真实 TCP 接入验证满载拒绝路径。
    let reserved = stats
        .connection_slots
        .clone()
        .acquire_many_owned((MAX_CONNECTIONS - 1) as u32)
        .await
        .unwrap();
    for _ in 0..REJECTED {
        let mut excess = TcpStream::connect(address).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), excess.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    assert_eq!(stats.client_count().await, 1);
    existing.send(Message::Text(serde_json::json!({
        "route": share_type_public::Routes::JOIN as i32,
        "data": {"game_id": GameId::LANDLORD, "name":"existing", "password":"admission-room"},
    }).to_string().into())).await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = existing.next().await.unwrap().unwrap() {
                let response: Value = serde_json::from_str(&text).unwrap();
                if response["route"] == share_type_public::Routes::JOIN as i32 {
                    return response;
                }
            }
        }
    })
    .await
    .expect("connection saturation must not interrupt existing requests");
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);

    drop(reserved);
    stop.stop();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
    assert_eq!(stats.connection_slots.available_permits(), MAX_CONNECTIONS);
    let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    let rejected_total: usize = logs
        .lines()
        .filter_map(|line| {
            line.split_once("rejected_connections=").map(|(_, value)| {
                value
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
            })
        })
        .sum();
    assert_eq!(
        rejected_total, REJECTED,
        "shutdown must report every pending rejection"
    );
    assert!(logs.contains("admission_stage") && logs.contains("connections"));
    assert!(logs.contains("admission-diagnostic-test"));
}
