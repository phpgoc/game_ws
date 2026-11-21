use super::*;

#[tokio::test]
async fn outbound_frame_overflow_removes_only_the_slow_peer_and_releases_its_seat() {
    overflow_cleans_connection(false).await;
}

#[tokio::test]
async fn outbound_byte_overflow_removes_only_the_slow_peer_and_releases_its_seat() {
    overflow_cleans_connection(true).await;
}

async fn overflow_cleans_connection(large_messages: bool) {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let url = format!("ws://{address}");
    let (mut slow, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut slow, "slow").await;
    joined(&mut slow).await;
    join(&mut peer, "peer").await;
    joined(&mut peer).await;
    let sender = stats
        .state
        .lock()
        .await
        .rooms
        .values()
        .next()
        .unwrap()
        .peers[0]
        .as_ref()
        .unwrap()
        .sender
        .clone();
    // 当前线程不让 writer 运行，确定性模拟积压；不依赖操作系统 TCP 缓冲区大小。
    let (message, attempts) = if large_messages {
        (Message::Text("x".repeat(1024 * 1024).into()), 5)
    } else {
        (
            Message::Ping(Vec::new().into()),
            OUTBOUND_QUEUE_CAPACITY + 1,
        )
    };
    let overflowed = (0..attempts).any(|_| sender.send(message.clone()).is_err());
    assert!(
        overflowed,
        "outbound limit rejects without waiting for the socket"
    );
    let cleaned = tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
        loop {
            if let Message::Text(text) = peer.next().await.unwrap().unwrap() {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["code"] == P2pWsCode::PEER_LEFT as i32 {
                    assert_eq!(event["data"]["peer_position"], 0);
                    break;
                }
            }
        }
    })
    .await;
    if cleaned.is_ok() {
        assert_eq!(stats.state.lock().await.memberships.len(), 1);
        assert!(!task.is_finished());
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, "replacement").await;
        joined(&mut replacement).await;
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
    }
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    cleaned.expect("outbound overflow cleans only the offending connection");
    closed(&mut slow).await;
}
