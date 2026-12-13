use super::RecursivePayload;
use crate::runtime::*;
use std::{process::Command, sync::atomic::AtomicUsize};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn join(client: &mut Client, session: Option<&str>) {
    client.send(Message::Text(serde_json::json!({
        "route": P2pRoutes::JOIN as i32,
        "data": {"game": "quoridor", "room": "payload-room", "name": "peer", "session_id": session},
    }).to_string().into())).await.unwrap();
}

async fn joined(client: &mut Client) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = client.next().await {
            let frame = frame.expect("healthy peer transport remains usable");
            let Message::Text(text) = frame else {
                assert!(
                    !matches!(frame, Message::Close(_)),
                    "healthy peer must remain connected"
                );
                continue;
            };
            let response: Value = serde_json::from_str(&text).unwrap();
            if response["route"] == P2pRoutes::JOIN as i32 {
                assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                return;
            }
        }
        panic!("healthy peer must receive JOIN response");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn recursive_permission_panic_preserves_listener_peer_and_connection_capacity() {
    const CHILD_ENV: &str = "P2P_RECURSIVE_CONNECTION_PROBE";
    if std::env::var_os(CHILD_ENV).is_none() {
        // 未隔离的递归载荷可能让进程直接 abort；子进程使回归可以报告。
        let output = tokio::task::spawn_blocking(|| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "runtime::connection_tasks::tests::listener::recursive_permission_panic_preserves_listener_peer_and_connection_capacity", "--nocapture"])
                .env(CHILD_ENV, "1")
                .output().unwrap()
        }).await.unwrap();
        assert!(
            output.status.success(),
            "recursive connection probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for constructor_panic in [false, true] {
        let drops = Arc::new(AtomicUsize::new(0));
        let options = P2pRuntimeOptions {
            max_connections: 2,
            #[cfg(feature = "official")]
            official_rooms: false,
            turn_permission_checker: Some(Arc::new({
                let drops = drops.clone();
                move |session| {
                    if constructor_panic && session.as_deref() == Some("panic") {
                        std::panic::panic_any(RecursivePayload {
                            drops: drops.clone(),
                            nested: false,
                        });
                    }
                    let drops = drops.clone();
                    Box::pin(async move {
                        if session.as_deref() == Some("panic") {
                            std::panic::panic_any(RecursivePayload {
                                drops,
                                nested: false,
                            });
                        }
                        true
                    })
                }
            })),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("ws://{address}");
        let ice = IceServiceConfig::new(
            vec!["stun:stun.example.test:3478".into()],
            vec!["turn:turn.example.test:3478?transport=udp".into()],
            "connection-test-secret".into(),
            600,
        )
        .unwrap();
        let (stop, signal) = watch::channel(false);
        let (ready, listening) = std::sync::mpsc::sync_channel(1);
        let task = tokio::spawn(run_p2p_listener_until_stopped_with_options(
            listener,
            ice,
            Duration::from_secs(60),
            Duration::from_secs(20),
            signal,
            Some(ready),
            options,
        ));
        let stats = tokio::task::spawn_blocking(move || {
            listening.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        let budgets = stats.state.lock().await.queue_budgets.clone();
        let inbound = budgets.inbound.available_permits();
        let outbound = budgets.outbound.available_permits();
        let (mut peer, _) = connect_async(&url).await.unwrap();
        join(&mut peer, None).await;
        joined(&mut peer).await;
        let (mut actor, _) = connect_async(&url).await.unwrap();
        join(&mut actor, Some("panic")).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if drops.load(Ordering::SeqCst) == 1 && stats.client_count() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed connection must release its capacity and safely drop its payload");
        assert!(
            !task.is_finished(),
            "one callback panic cannot stop the listener"
        );
        assert_eq!(stats.state.lock().await.memberships.len(), 1);
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, None).await;
        joined(&mut replacement).await;
        assert_eq!(stats.client_count(), 2);
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
        stop.send_replace(true);
        let stopped = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stopped.client_count(), 0);
        assert_eq!(stopped.room_count().await, 0);
        assert!(stopped.state.lock().await.memberships.is_empty());
        assert_eq!(budgets.inbound.available_permits(), inbound);
        assert_eq!(budgets.outbound.available_permits(), outbound);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "secondary payload must not be recursively dropped"
        );
        assert!(TcpListener::bind(address).await.is_ok());
    }
}
