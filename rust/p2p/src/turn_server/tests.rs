use std::net::{IpAddr, Ipv4Addr};

use turn::client::{Client, ClientConfig};
use util::Conn;

use super::*;
use crate::config::IceServiceConfig;

pub(super) fn embedded_config() -> EmbeddedTurnConfig {
    EmbeddedTurnConfig::new(
        "127.0.0.1:0".parse().expect("listen address"),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        55_000,
        60_000,
        "p2p-test".into(),
        "embedded-turn-test-secret".into(),
        600,
    )
    .expect("embedded TURN config")
}

#[tokio::test]
async fn serves_stun_binding_and_authenticated_turn_allocation() {
    let config = embedded_config();
    let server = start_embedded_turn(&config).await.expect("TURN server");
    let address = server.listen_addr();
    let ice = IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .expect("ICE config");
    let event = ice.issue_event(7, 0).expect("credentials");
    let turn_ice = &event.ice_servers[1];
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    let client = Client::new(ClientConfig {
        stun_serv_addr: address.to_string(),
        turn_serv_addr: address.to_string(),
        username: turn_ice.username.clone().expect("username"),
        password: turn_ice.credential.clone().expect("credential"),
        realm: config.realm.clone(),
        software: "p2p-test".into(),
        rto_in_ms: 0,
        conn: Arc::new(socket),
        vnet: None,
    })
    .await
    .expect("TURN client");
    client.listen().await.expect("client listener");

    let mapped = client
        .send_binding_request()
        .await
        .expect("STUN binding response");
    assert_eq!(mapped.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    let relay = client.allocate().await.expect("TURN allocation");
    let relay_addr = relay.local_addr().expect("relay address");
    assert_eq!(relay_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert!((55_000..=60_000).contains(&relay_addr.port()));

    drop(relay);
    client.close().await.expect("close client");
    server.close().await.expect("close server");
}
