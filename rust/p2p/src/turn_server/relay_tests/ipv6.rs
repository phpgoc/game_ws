use super::*;
use crate::config::IceServiceConfig;
use stun::{
    attributes::{ATTR_REALM, ATTR_USERNAME},
    fingerprint::FINGERPRINT,
    integrity::MessageIntegrity,
    message::{
        BINDING_REQUEST, BINDING_SUCCESS, CLASS_REQUEST, CLASS_SUCCESS_RESPONSE, Getter,
        METHOD_ALLOCATE, Message, MessageType,
    },
    textattrs::{Realm, Username},
};
use turn::proto::{
    PROTO_UDP, relayaddr::RelayedAddress, reqfamily::REQUESTED_FAMILY_IPV6,
    reqtrans::RequestedTransport,
};

#[test]
fn ipv6_allocate_binding_and_shutdown_do_not_wait_for_the_blocking_pool() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut config = super::super::tests::embedded_config();
        config.listen_addr = "[::1]:0".parse().unwrap();
        config.public_ip = "::1".parse().unwrap();
        config.relay_bind_ip = config.public_ip;
        let server = start_embedded_turn(&config).await.unwrap();
        let address = server.listen_addr();
        let socket = UdpSocket::bind("[::1]:0").await.unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, ready) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            let _ = wait.recv();
        });
        ready.await.unwrap();
        let nonce =
            super::super::authentication_tests::challenge(&socket, address, &config.realm).await;
        let credentials = IceServiceConfig::new(
            vec![format!("stun:{address}")],
            vec![format!("turn:{address}?transport=udp")],
            config.turn_secret.clone(),
            config.credential_ttl_seconds,
        )
        .unwrap()
        .issue_event(7, 0)
        .unwrap()
        .ice_servers
        .remove(1);
        let username = credentials.username.unwrap();
        let mut allocate = Message::new();
        allocate
            .build(&[
                Box::new(stun::agent::TransactionId::new()),
                Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
                Box::new(RequestedTransport {
                    protocol: PROTO_UDP,
                }),
                Box::new(REQUESTED_FAMILY_IPV6),
                Box::new(Username::new(ATTR_USERNAME, username.clone())),
                Box::new(Realm::new(ATTR_REALM, config.realm.clone())),
                Box::new(nonce),
                Box::new(MessageIntegrity::new_long_term_integrity(
                    username,
                    config.realm,
                    credentials.credential.unwrap(),
                )),
                Box::new(FINGERPRINT),
            ])
            .unwrap();
        let response = exchange(&socket, address, allocate).await;
        assert_eq!(response.typ.class, CLASS_SUCCESS_RESPONSE);
        let mut relay = RelayedAddress::default();
        relay.get_from(&response).unwrap();
        assert_eq!(relay.ip, config.public_ip);
        assert!((config.relay_min_port..=config.relay_max_port).contains(&relay.port));
        let relay_address = SocketAddr::new(relay.ip, relay.port);
        assert!(UdpSocket::bind(relay_address).await.is_err());
        let mut binding = Message::new();
        binding
            .build(&[
                Box::new(stun::agent::TransactionId::new()),
                Box::new(BINDING_REQUEST),
            ])
            .unwrap();
        assert_eq!(
            exchange(&socket, address, binding).await.typ,
            BINDING_SUCCESS
        );
        tokio::time::timeout(Duration::from_secs(2), server.close())
            .await
            .expect("IPv6 TURN shutdown must not wait for the blocking pool")
            .unwrap();
        assert!(UdpSocket::bind(address).await.is_ok());
        assert!(UdpSocket::bind(relay_address).await.is_ok());
        // 此前所有网络请求和服务端清理都在 blocking worker 仍被占用时完成。
        drop(release);
        worker.await.unwrap();
    });
}

async fn exchange(socket: &UdpSocket, server: SocketAddr, request: Message) -> Message {
    socket.send_to(&request.raw, server).await.unwrap();
    let mut buffer = [0; 2048];
    let (size, source) =
        tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buffer))
            .await
            .expect("IPv6 TURN must respond while the blocking pool is occupied")
            .unwrap();
    assert_eq!(source, server);
    let mut response = Message {
        raw: buffer[..size].to_vec(),
        ..Default::default()
    };
    response.decode().unwrap();
    assert_eq!(response.transaction_id, request.transaction_id);
    response
}
