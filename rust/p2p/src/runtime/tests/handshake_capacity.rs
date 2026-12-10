use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn handshake_slots(stats: &P2pRuntimeStats, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.handshake_slots.available_permits() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("handshake slots reach the expected count");
}

async fn clients(stats: &P2pRuntimeStats, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("connection count reaches the expected value");
}

#[tokio::test]
async fn handshake_limit_preserves_existing_peer_and_allows_retry_after_disconnect() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let (mut existing, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut existing, "existing").await;
    joined(&mut existing).await;
    handshake_slots(&stats, MAX_CONCURRENT_HANDSHAKES).await;

    // 保留其余名额，使用一个真实慢握手验证达到生产上限后的接入路径。
    let reserved = stats
        .handshake_slots
        .clone()
        .acquire_many_owned((MAX_CONCURRENT_HANDSHAKES - 1) as u32)
        .await
        .unwrap();
    let stalled = TcpStream::connect(address).await.unwrap();
    handshake_slots(&stats, 0).await;
    clients(&stats, 2).await;
    let mut excess = TcpStream::connect(address).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), excess.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0,
        "handshake capacity rejects before creating another connection task"
    );
    clients(&stats, 2).await;

    join(&mut existing, "existing").await;
    let response = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = existing.next().await.unwrap().unwrap() {
                let response: Value = serde_json::from_str(&text).unwrap();
                if response["route"] == P2pRoutes::JOIN as i32 {
                    break response;
                }
            }
        }
    })
    .await
    .expect("existing peer still receives application responses");
    assert_eq!(response["code"], WsResponseCode::NO_PERMISSION as i32);
    assert_eq!(stats.room_count().await, 1);
    assert_eq!(stats.state.lock().await.memberships.len(), 1);

    drop(stalled);
    handshake_slots(&stats, 1).await;
    clients(&stats, 1).await;
    let (mut replacement, _) = tokio::time::timeout(
        Duration::from_secs(2),
        connect_async(format!("ws://{address}")),
    )
    .await
    .expect("replacement completes its handshake")
    .unwrap();
    join(&mut replacement, "replacement").await;
    joined(&mut replacement).await;
    handshake_slots(&stats, 1).await;
    assert_eq!(stats.state.lock().await.memberships.len(), 2);

    // 再占满一次，确认停服不会等待慢握手期限，也归还独立名额。
    let _stalled = TcpStream::connect(address).await.unwrap();
    handshake_slots(&stats, 0).await;
    drop(reserved);
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
}

#[tokio::test]
async fn connection_churn_preserves_new_handshakes_live_peers_and_shutdown_capacity() {
    let (stop, stats, address, server) = start(P2pRuntimeOptions::default()).await;
    let url = format!("ws://{address}");
    let (mut existing, _) = connect_async(&url).await.unwrap();
    join(&mut existing, "existing").await;
    joined(&mut existing).await;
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
        .expect("connection churn must preserve handshakes and the existing P2P peer");
    }
    assert_eq!(stats.state.lock().await.memberships.len(), 1);
    stop.send_replace(true);
    let stopped = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    assert_eq!(
        stats.handshake_slots.available_permits(),
        MAX_CONCURRENT_HANDSHAKES
    );
    let _rebound = tokio::net::TcpListener::bind(address).await.unwrap();
}
