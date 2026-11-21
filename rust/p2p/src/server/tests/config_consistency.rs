use super::*;
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use turn::client::{Client, ClientConfig};
use util::Conn;

fn mismatched_configs(address: std::net::SocketAddr) -> Vec<(P2pServiceConfig, &'static str)> {
    let mut secret = config(address);
    secret.turn.turn_secret = "updated-valid-turn-secret".into();
    let mut shorter_ttl = config(address);
    shorter_ttl.turn.credential_ttl_seconds = 300;
    let mut longer_ttl = config(address);
    longer_ttl.turn.credential_ttl_seconds = 1200;
    vec![
        (secret, "secret"),
        (shorter_ttl, "TTL"),
        (longer_ttl, "TTL"),
    ]
}

#[tokio::test]
async fn inconsistent_credentials_fail_before_standalone_tcp_binding() {
    let occupied_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for address in [
        occupied_udp.local_addr().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
    ] {
        for (invalid, field) in mismatched_configs(address) {
            let error = run_p2p_server_with_options(
                &occupied_tcp.local_addr().unwrap().to_string(),
                invalid,
                P2pRuntimeOptions::default(),
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains(field),
                "{field} mismatch must fail before TCP binding: {error:#}",
            );
        }
    }
}

#[tokio::test]
async fn inconsistent_credentials_release_listener_without_starting_turn_or_announcing_ready() {
    let occupied_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for address in [
        occupied_udp.local_addr().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
    ] {
        for (invalid, field) in mismatched_configs(address) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let tcp = listener.local_addr().unwrap();
            let (_stop, signal) = watch::channel(false);
            let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
            let result = run_p2p_server_on_listener_until_stopped_with_options(
                listener,
                invalid,
                signal,
                ready,
                P2pRuntimeOptions::default(),
            )
            .await;
            let error = match result {
                Ok(_) => panic!("inconsistent {field} must fail"),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains(field),
                "{field} mismatch must fail before TURN binding: {error:#}",
            );
            assert!(matches!(
                ready_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            ));
            assert!(TcpListener::bind(tcp).await.is_ok());
        }
    }
}

async fn response_matching(
    socket: &mut WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
                let value = serde_json::from_str(&text).unwrap();
                if predicate(&value) {
                    return value;
                }
            }
        }
    })
    .await
    .expect("P2P response arrives")
}

#[tokio::test]
async fn consistent_updated_credentials_from_signaling_allocate_a_real_turn_relay() {
    use share_type_public::{P2pRoutes, P2pWsCode, WsP2pIceConfigEvent, WsResponseCode};

    for automatic_port in [false, true] {
        let reserved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp = reserved.local_addr().unwrap();
        let mut config = config(if automatic_port {
            "127.0.0.1:0".parse().unwrap()
        } else {
            udp
        });
        config.turn.turn_secret = "updated-consistent-turn-secret".into();
        config.turn.credential_ttl_seconds = 300;
        config.ice = IceServiceConfig::new(
            vec![format!("stun:{udp}")],
            vec![format!("turn:{udp}?transport=udp")],
            config.turn.turn_secret.clone(),
            config.turn.credential_ttl_seconds,
        )
        .unwrap();
        let realm = config.turn.realm.clone();
        drop(reserved);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = listener.local_addr().unwrap();
        let (stop, signal) = watch::channel(false);
        let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
        let task = tokio::spawn(run_p2p_server_on_listener_until_stopped(
            listener, config, signal, ready,
        ));
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
        let mut peers = Vec::new();
        for name in ["first", "second"] {
            let (mut peer, _) = connect_async(format!("ws://{tcp}")).await.unwrap();
            peer.send(Message::Text(
                serde_json::json!({
                    "route": P2pRoutes::JOIN as i32,
                    "data": {"game": "quoridor", "room": "consistent-turn", "name": name},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let response =
                response_matching(&mut peer, |value| value["route"] == P2pRoutes::JOIN as i32)
                    .await;
            assert_eq!(response["code"], WsResponseCode::JOINED as i32);
            peers.push(peer);
        }
        for peer in &mut peers {
            peer.send(Message::Text(
                serde_json::json!({
                    "route": P2pRoutes::NETWORK_RESULT as i32, "data": {"direct": false},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let response = response_matching(peer, |value| {
                value["route"] == P2pRoutes::NETWORK_RESULT as i32
            })
            .await;
            assert_eq!(response["code"], WsResponseCode::OK as i32);
        }
        let response = response_matching(&mut peers[0], |value| {
            value["code"] == P2pWsCode::ICE_CONFIG as i32 && value["data"]["turn_enabled"] == true
        })
        .await;
        let event: WsP2pIceConfigEvent = serde_json::from_value(response["data"].clone()).unwrap();
        let credentials = &event.ice_servers[1];
        let address = event.ice_servers[0].urls[0].strip_prefix("stun:").unwrap();
        let client = Client::new(ClientConfig {
            stun_serv_addr: address.to_owned(),
            turn_serv_addr: address.to_owned(),
            username: credentials.username.clone().unwrap(),
            password: credentials.credential.clone().unwrap(),
            realm,
            software: "consistent-signaling-turn-test".into(),
            rto_in_ms: 0,
            conn: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            vnet: None,
        })
        .await
        .unwrap();
        client.listen().await.unwrap();
        let allocation = tokio::time::timeout(Duration::from_secs(2), client.allocate()).await;
        // 即使凭证无效，也先清理真实网络任务，再报告回归失败。
        stop.send(true).unwrap();
        let stats = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        client.close().await.unwrap();
        assert_eq!(stats.client_count(), 0);
        assert_eq!(stats.room_count().await, 0);
        let relay = allocation
            .expect("TURN allocation finishes")
            .expect("signaling credentials authenticate");
        assert!(UdpSocket::bind(relay.local_addr().unwrap()).await.is_ok());
        assert!(UdpSocket::bind(address).await.is_ok());
        assert!(TcpListener::bind(tcp).await.is_ok());
    }
}
