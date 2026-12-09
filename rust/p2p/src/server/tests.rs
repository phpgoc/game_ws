use super::*;
use crate::config::{EmbeddedTurnConfig, IceServiceConfig};
use std::net::{IpAddr, Ipv4Addr};
use tokio::net::UdpSocket;

mod cancellation;
mod config_consistency;
mod lifecycle;
mod prepared;
mod recovery;
mod supervision;

fn config(turn_addr: std::net::SocketAddr) -> P2pServiceConfig {
    P2pServiceConfig {
        ice: IceServiceConfig::new(
            vec!["stun:127.0.0.1:3478".into()],
            vec!["turn:127.0.0.1:3478?transport=udp".into()],
            "startup-test-secret".into(),
            600,
        )
        .unwrap(),
        turn: EmbeddedTurnConfig::new(
            turn_addr,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            55000,
            60000,
            "startup-test".into(),
            "startup-test-secret".into(),
            600,
        )
        .unwrap(),
    }
}

fn isolated_config(last_octet: u8) -> P2pServiceConfig {
    // 20–24 分配给取消和预绑定用例。释放后重绑的端口不能被其他用例的
    // 127.0.0.1 出站连接或临时 listener 抢占，否则会把端口复用误判为泄漏。
    let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, last_octet));
    let mut result = config(std::net::SocketAddr::new(ip, 0));
    result.turn.public_ip = ip;
    result.turn.relay_bind_ip = ip;
    result
}

#[tokio::test]
async fn invalid_capacity_fails_before_starting_embedded_turn() {
    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_stop, signal) = watch::channel(false);
    let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
    let result = run_p2p_server_on_listener_until_stopped_with_options(
        listener,
        config(occupied.local_addr().unwrap()),
        signal,
        ready,
        P2pRuntimeOptions {
            max_connections: 0,
            ..P2pRuntimeOptions::default()
        },
    )
    .await;
    let error = match result {
        Ok(_) => panic!("zero capacity must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("max_connections"),
        "configuration must be checked before binding TURN: {error:#}"
    );
    assert!(matches!(
        ready_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn standalone_invalid_capacity_fails_before_binding_tcp() {
    let occupied_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let result = run_p2p_server_with_options(
        &occupied_tcp.local_addr().unwrap().to_string(),
        config("127.0.0.1:0".parse().unwrap()),
        P2pRuntimeOptions {
            max_connections: 0,
            ..P2pRuntimeOptions::default()
        },
    )
    .await;
    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("max_connections"),
        "invalid options must be checked before binding TCP: {error:#}"
    );
}

#[tokio::test]
async fn mutated_turn_secret_is_rejected_before_binding_socket() {
    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut turn = config(occupied.local_addr().unwrap()).turn;
    turn.turn_secret = "short".into();
    let result = start_embedded_turn(&turn).await;
    let error = match result {
        Ok(server) => {
            server.close().await.unwrap();
            panic!("short secret must fail")
        }
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("secret"),
        "revalidate public configuration before binding UDP: {error:#}"
    );
}

#[tokio::test]
async fn invalid_turn_configuration_is_rejected_before_binding_tcp() {
    let occupied_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut invalid = config("127.0.0.1:0".parse().unwrap());
    invalid.turn.realm = String::new();
    let error = run_p2p_server_with_options(
        &occupied_tcp.local_addr().unwrap().to_string(),
        invalid,
        P2pRuntimeOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("realm"),
        "TURN settings must be validated before TCP startup: {error:#}"
    );
}

#[tokio::test]
async fn mutated_turn_fields_are_revalidated_before_binding_udp() {
    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let original = config(occupied.local_addr().unwrap()).turn;
    let mut invalid_cases = Vec::new();

    let mut invalid = original.clone();
    invalid.credential_ttl_seconds = 59;
    invalid_cases.push((invalid, "TTL"));
    let mut invalid = original.clone();
    invalid.credential_ttl_seconds = 86_401;
    invalid_cases.push((invalid, "TTL"));
    let mut invalid = original.clone();
    invalid.public_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    invalid_cases.push((invalid, "unicast"));
    let mut invalid = original.clone();
    invalid.public_ip = "224.0.0.1".parse().unwrap();
    invalid_cases.push((invalid, "unicast"));
    let mut invalid = original.clone();
    invalid.public_ip = "::1".parse().unwrap();
    invalid_cases.push((invalid, "IP family"));
    let mut invalid = original.clone();
    invalid.relay_bind_ip = "::1".parse().unwrap();
    invalid_cases.push((invalid, "IP family"));
    let mut invalid = original.clone();
    invalid.relay_min_port = 0;
    invalid_cases.push((invalid, "port range"));
    let mut invalid = original.clone();
    invalid.relay_max_port = invalid.relay_min_port - 1;
    invalid_cases.push((invalid, "port range"));
    let mut invalid = original.clone();
    invalid.realm = " \t".into();
    invalid_cases.push((invalid, "realm"));
    let mut invalid = original.clone();
    invalid.realm = "x".repeat(129);
    invalid_cases.push((invalid, "realm"));
    let mut invalid = original;
    invalid.realm = "realm\n".into();
    invalid_cases.push((invalid, "realm"));

    for (invalid, expected) in invalid_cases {
        let error = match start_embedded_turn(&invalid).await {
            Ok(server) => {
                server.close().await.unwrap();
                panic!("invalid TURN {expected} must fail")
            }
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(expected),
            "expected {expected} validation before UDP binding: {error:#}"
        );
    }
}

#[tokio::test]
async fn invalid_turn_configuration_closes_listener_without_announcing_ready() {
    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut invalid = config(occupied.local_addr().unwrap());
    invalid.turn.realm.clear();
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
        Ok(_) => panic!("invalid TURN realm must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("realm"),
        "TURN settings must be validated before UDP startup: {error:#}"
    );
    assert!(matches!(
        ready_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
}
