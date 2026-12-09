use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::connect_async;

#[tokio::test]
async fn responsive_peer_outlives_idle_timeout_but_silent_peer_expires() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "heartbeat-test-secret".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_p2p_listener_until_stopped(
        listener,
        ice,
        Duration::from_secs(1),
        Duration::from_secs(60),
        signal,
        Some(ready),
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{address}");
    let (mut responsive, _) = connect_async(&url).await.unwrap();
    let (_silent, _) = connect_async(&url).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both P2P clients register");

    let end = tokio::time::Instant::now() + Duration::from_millis(2500);
    let mut pings = 0;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(end) => break,
            frame = responsive.next() => match frame {
                Some(Ok(Message::Ping(payload))) => {
                    pings += 1;
                    responsive.send(Message::Pong(payload)).await.unwrap();
                }
                Some(Ok(Message::Pong(_))) => {},
                other => panic!("responsive P2P peer disconnected while answering heartbeats: {other:?}"),
            },
        }
    }
    assert!(
        pings >= 2,
        "server must send more than its initial heartbeat"
    );
    assert_eq!(
        stats.client_count(),
        1,
        "only the silent P2P peer should expire"
    );

    responsive
        .send(Message::Text(
            serde_json::json!({
                "route": P2pRoutes::JOIN as i32,
                "data": {"game":"quoridor", "room":"heartbeat-room", "name":"responsive"},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match responsive.next().await.unwrap().unwrap() {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["route"] == P2pRoutes::JOIN as i32 {
                        return value;
                    }
                }
                Message::Ping(payload) => responsive.send(Message::Pong(payload)).await.unwrap(),
                _ => {}
            }
        }
    })
    .await
    .expect("responsive P2P peer can still join after multiple idle periods");
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
}
