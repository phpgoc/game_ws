use super::*;
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use turn::client::{Client, ClientConfig};
use util::Conn;

#[tokio::test]
async fn cancelling_server_cleans_members_and_releases_live_turn_allocation() {
    assert_server_cancellation(true).await;
}

#[tokio::test]
async fn cancelling_standalone_server_releases_peer_and_live_turn_allocation() {
    assert_server_cancellation(false).await;
}

async fn assert_server_cancellation(on_listener: bool) {
    let mut config = isolated_config(if on_listener { 20 } else { 21 });
    let listener = TcpListener::bind(config.turn.listen_addr).await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let reserved = UdpSocket::bind(config.turn.listen_addr).await.unwrap();
    let udp = reserved.local_addr().unwrap();
    drop(reserved);
    config.turn.listen_addr = udp;
    let ice = config.ice_for_bound_turn(udp).unwrap();
    let event = ice.issue_event(7, 0).unwrap();
    let credentials = &event.ice_servers[1];
    let realm = config.turn.realm.clone();
    let (_stop, signal) = watch::channel(false);
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    let (mut task, stats) = if on_listener {
        let task = tokio::spawn(async move {
            run_p2p_server_on_listener_until_stopped(listener, config, signal, ready)
                .await
                .map(|_| ())
        });
        let stats = tokio::task::spawn_blocking(move || {
            receiver.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        (task, Some(stats))
    } else {
        drop(listener);
        let task = tokio::spawn(async move {
            run_p2p_server_with_options(&tcp.to_string(), config, P2pRuntimeOptions::default())
                .await
        });
        (task, None)
    };
    let (mut peer, _) = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(peer) = connect_async(format!("ws://{tcp}")).await {
                break peer;
            }
            if task.is_finished() {
                let result = (&mut task).await;
                panic!("P2P service stopped during startup: {result:?}");
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    peer.send(Message::Text(
        serde_json::json!({
            "route": share_type_public::P2pRoutes::JOIN as i32,
            "data": {"game": "quoridor", "room": "cancel-server", "name": "owner"},
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = peer.next().await.unwrap().unwrap() {
                let response: serde_json::Value = serde_json::from_str(&text).unwrap();
                if response["route"] == share_type_public::P2pRoutes::JOIN as i32 {
                    assert_eq!(
                        response["code"],
                        share_type_public::WsResponseCode::JOINED as i32
                    );
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    if let Some(stats) = &stats {
        assert_eq!(stats.room_count().await, 1);
    }
    let client = Client::new(ClientConfig {
        stun_serv_addr: udp.to_string(),
        turn_serv_addr: udp.to_string(),
        username: credentials.username.clone().unwrap(),
        password: credentials.credential.clone().unwrap(),
        realm,
        software: "cancel-p2p-server-test".into(),
        rto_in_ms: 0,
        conn: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    let relay = tokio::time::timeout(Duration::from_secs(2), client.allocate())
        .await
        .unwrap()
        .unwrap();
    let relay_addr = relay.local_addr().unwrap();

    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    let cleaned = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let rooms_gone = match &stats {
                Some(stats) => stats.client_count() == 0 && stats.room_count().await == 0,
                None => true,
            };
            if rooms_gone
                && let (Ok(_tcp), Ok(_control), Ok(_relay)) = (
                    TcpListener::bind(tcp).await,
                    UdpSocket::bind(udp).await,
                    UdpSocket::bind(relay_addr).await,
                )
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    // 保持客户端 allocation 存活直到确认服务端清理，不能靠客户端主动释放掩盖泄漏。
    client.close().await.unwrap();
    drop(relay);
    assert!(
        cleaned.is_ok(),
        "cancelled server must release members, TCP, TURN and relay"
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(Ok(frame)) = peer.next().await {
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await
    .expect("cancelled server closes its peer socket");
}
