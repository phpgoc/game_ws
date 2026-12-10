use super::*;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_tungstenite::connect_async;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_handshakes_have_a_separate_limit_and_release_slots() {
    let (stop, stop_signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "handshake-capacity-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(20),
        },
        DefaultHookHandler,
        stop_signal,
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let address = stats.listen_addr();

    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
    let reserved = stats
        .handshake_slots
        .clone()
        .acquire_many_owned((MAX_CONCURRENT_HANDSHAKES - 1) as u32)
        .await
        .unwrap();
    let pending = TcpStream::connect(address).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.handshake_slots.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all concurrent handshake slots are occupied");

    let mut excess = TcpStream::connect(address).await.unwrap();
    let mut buffer = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), excess.read(&mut buffer))
            .await
            .unwrap()
            .unwrap(),
        0,
        "excess handshake must be closed before WebSocket upgrade"
    );

    drop(pending);
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.handshake_slots.available_permits() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("disconnect releases its handshake slot");

    let mut malformed = TcpStream::connect(address).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.handshake_slots.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("malformed connection acquires the remaining handshake slot");
    malformed
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.handshake_slots.available_permits() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed handshake releases the slot for a valid retry");
    let (client, _) = tokio::time::timeout(
        Duration::from_secs(2),
        connect_async(format!("ws://{address}")),
    )
    .await
    .expect("replacement handshake completes")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement client registers after upgrade");
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.handshake_slots.available_permits() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completed WebSocket upgrade releases its handshake slot");

    let _pending = TcpStream::connect(address).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.handshake_slots.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("incomplete handshake holds a slot before shutdown");
    drop(reserved);
    stop.stop();
    let final_stats = tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(final_stats.client_count().await, 0);
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
    drop(client);
    drop(excess);
}

#[tokio::test]
async fn connection_churn_preserves_new_handshakes_live_peers_and_shutdown_capacity() {
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "listener-churn",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(30),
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
    let url = format!("ws://{address}");
    let (mut existing, _) = connect_async(&url).await.unwrap();
    for sequence in 0..4u8 {
        let failures = futures_util::future::join_all((0..32).map(|_| async {
            let mut client = TcpStream::connect(address).await.unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .ok();
            let mut buffer = Vec::new();
            let _ = client.read_to_end(&mut buffer).await;
        }));
        tokio::time::timeout(Duration::from_secs(3), async {
            let ((), replacement) = tokio::join!(
                async {
                    failures.await;
                },
                connect_async(&url)
            );
            drop(replacement.unwrap());
            existing
                .send(Message::Ping(vec![sequence].into()))
                .await
                .unwrap();
            loop {
                if let Message::Pong(payload) = existing.next().await.unwrap().unwrap() {
                    assert_eq!(payload.as_ref(), &[sequence]);
                    break;
                }
            }
        })
        .await
        .expect("connection churn must preserve handshakes and existing transports");
    }
    stop.stop();
    let stopped = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
    assert_eq!(
        stats.connection_slots.available_permits(),
        super::super::MAX_CONNECTIONS
    );
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
    let _rebound = tokio::net::TcpListener::bind(address).await.unwrap();
}
