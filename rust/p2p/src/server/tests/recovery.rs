use super::*;
use crate::turn_server::failure_fixture::{self, Failure};
use futures_util::{SinkExt, StreamExt};
use std::{io::ErrorKind, sync::Arc, sync::atomic::Ordering};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use turn::client::{Client, ClientConfig};
use util::Conn;

#[tokio::test]
async fn interrupted_turn_receives_preserve_signaling_and_live_relay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let config = config("127.0.0.1:0".parse().unwrap());
    let (turn, fail) = failure_fixture::start(&config.turn).await;
    let udp = turn.listen_addr();
    let ice = config.ice_for_bound_turn(udp).unwrap();
    let credentials = ice.issue_event(7, 0).unwrap().ice_servers.remove(1);
    let (stop, signal) = watch::channel(false);
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(crate::lifecycle::run_owned(
        move |signal| {
            super::super::supervision::run(
                listener,
                ice,
                P2pRuntimeOptions::default(),
                signal,
                Some(ready),
                turn,
            )
        },
        signal,
    ));
    let stats =
        tokio::task::spawn_blocking(move || receiver.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let (mut peer, _) = connect_async(format!("ws://{tcp}")).await.unwrap();
    peer.send(Message::Text(
        serde_json::json!({
            "route": share_type_public::P2pRoutes::JOIN as i32,
            "data": {"game": "quoridor", "room": "turn-recovery", "name": "owner"},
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
    let client = Client::new(ClientConfig {
        stun_serv_addr: udp.to_string(),
        turn_serv_addr: udp.to_string(),
        username: credentials.username.unwrap(),
        password: credentials.credential.unwrap(),
        realm: config.turn.realm,
        software: "turn-receive-recovery-test".into(),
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
    let relay_address = relay.local_addr().unwrap();
    let destination = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let destination_address = destination.local_addr().unwrap();
    for interruptions in [1, 3] {
        let (error, remaining) = Failure::io(ErrorKind::Interrupted, interruptions);
        fail.send_replace(Some(error));
        let binding = tokio::time::timeout(Duration::from_secs(2), client.send_binding_request())
            .await
            .expect("interrupted receive must recover")
            .unwrap();
        assert!(binding.ip().is_loopback());
        assert_eq!(remaining.load(Ordering::Relaxed), 0);
        // 既有 allocation 必须仍能双向转发，不能仅证明下一次 Binding 可用。
        tokio::time::timeout(
            Duration::from_secs(2),
            relay.send_to(b"outbound", destination_address),
        )
        .await
        .unwrap()
        .unwrap();
        let mut buffer = [0; 64];
        let (size, source) =
            tokio::time::timeout(Duration::from_secs(2), destination.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&buffer[..size], b"outbound");
        assert_eq!(source, relay_address);
        destination.send_to(b"inbound", source).await.unwrap();
        let (size, source) =
            tokio::time::timeout(Duration::from_secs(2), relay.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&buffer[..size], b"inbound");
        assert_eq!(source, destination_address);
        let ping = vec![interruptions as u8];
        peer.send(Message::Ping(ping.clone().into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Message::Pong(payload) = peer.next().await.unwrap().unwrap() {
                    assert_eq!(payload.as_ref(), ping.as_slice());
                    break;
                }
            }
        })
        .await
        .expect("existing signaling connection must stay usable");
        assert!(!task.is_finished());
        assert_eq!(stats.client_count(), 1);
        assert_eq!(stats.room_count().await, 1);
    }
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
    TcpListener::bind(tcp).await.unwrap();
    UdpSocket::bind(udp).await.unwrap();
    UdpSocket::bind(relay_address).await.unwrap();
    client.close().await.unwrap();
    drop(relay);
}
