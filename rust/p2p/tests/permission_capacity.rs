use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use p2p::{
    config::IceServiceConfig,
    runtime::{P2pRuntimeOptions, P2pRuntimeStats, run_p2p_listener_until_stopped_with_options},
};
use serde_json::{Value, json};
use share_type_public::{P2pRoutes, WsResponseCode};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

const PERMISSION_LIMIT: usize = 64;
type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct ActiveCheck(Arc<AtomicUsize>);

impl Drop for ActiveCheck {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn send_join(client: &mut Client, name: &str) {
    client
        .send(Message::Text(
            json!({
                "route":P2pRoutes::JOIN as i32,
                "data":{"game":"quoridor","room":name,"name":name,"session_id":name},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
}

async fn next_started(started: &mut mpsc::UnboundedReceiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(3), started.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn wait_clients(stats: &P2pRuntimeStats, expected: usize) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while stats.client_count() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("connection cleanup finishes");
}

#[tokio::test]
async fn permission_queries_are_bounded_and_disconnects_release_running_and_queued_work() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started) = mpsc::unbounded_channel();
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let active = active.clone();
        let peak = peak.clone();
        let calls = calls.clone();
        move |session| {
            // 统计构造查询时刻，不能通过提前构造大量未轮询 Future 绕过限制。
            calls.fetch_add(1, Ordering::SeqCst);
            let count = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(count, Ordering::SeqCst);
            let guard = ActiveCheck(active.clone());
            let session = session.unwrap();
            started_tx.send(session.clone()).unwrap();
            Box::pin(async move {
                let _guard = guard;
                if session == "healthy" {
                    true
                } else {
                    std::future::pending().await
                }
            })
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "permission-capacity-test-secret".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_p2p_listener_until_stopped_with_options(
        listener,
        ice,
        Duration::from_secs(60),
        Duration::from_secs(20),
        signal,
        Some(ready),
        options,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(3)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{address}");
    let mut clients = Vec::new();
    for index in 0..PERMISSION_LIMIT {
        let name = format!("pending-{index}");
        let (mut client, _) = connect_async(&url).await.unwrap();
        send_join(&mut client, &name).await;
        assert_eq!(next_started(&mut started).await, name);
        clients.push(client);
    }
    assert_eq!(active.load(Ordering::SeqCst), PERMISSION_LIMIT);
    let (mut cancelled, _) = connect_async(&url).await.unwrap();
    send_join(&mut cancelled, "queued-drop").await;
    let (mut waiting, _) = connect_async(&url).await.unwrap();
    send_join(&mut waiting, "queued-next").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), started.recv())
            .await
            .is_err(),
        "more than 64 permission queries must wait without being constructed"
    );
    assert_eq!(calls.load(Ordering::SeqCst), PERMISSION_LIMIT);
    assert_eq!(
        stats.room_count().await,
        0,
        "queued checks must not reserve seats"
    );

    drop(cancelled);
    wait_clients(&stats, PERMISSION_LIMIT + 1).await;
    drop(clients.pop().unwrap());
    assert_eq!(next_started(&mut started).await, "queued-next");
    assert_eq!(active.load(Ordering::SeqCst), PERMISSION_LIMIT);
    assert_eq!(calls.load(Ordering::SeqCst), PERMISSION_LIMIT + 1);

    let (mut healthy, _) = connect_async(&url).await.unwrap();
    send_join(&mut healthy, "healthy").await;
    drop(clients.pop().unwrap());
    assert_eq!(next_started(&mut started).await, "healthy");
    let joined = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match healthy.next().await.unwrap().unwrap() {
                Message::Text(text) => {
                    let response: Value = serde_json::from_str(&text).unwrap();
                    if response["route"] == P2pRoutes::JOIN as i32 {
                        break response;
                    }
                }
                Message::Ping(payload) => healthy.send(Message::Pong(payload)).await.unwrap(),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
    assert_eq!(stats.room_count().await, 1);

    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    assert_eq!(
        active.load(Ordering::SeqCst),
        0,
        "shutdown cancels every pending check"
    );
    assert_eq!(peak.load(Ordering::SeqCst), PERMISSION_LIMIT);
    assert_eq!(calls.load(Ordering::SeqCst), PERMISSION_LIMIT + 2);
    drop((clients, waiting, healthy));
}
