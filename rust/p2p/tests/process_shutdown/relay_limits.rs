use super::*;
use stun::{
    attributes::{ATTR_NONCE, ATTR_REALM, ATTR_USERNAME},
    error_code::{CODE_INSUFFICIENT_CAPACITY, ErrorCodeAttribute},
    fingerprint::FINGERPRINT,
    integrity::MessageIntegrity,
    message::{
        BINDING_REQUEST, BINDING_SUCCESS, CLASS_REQUEST, CLASS_SUCCESS_RESPONSE, Getter,
        METHOD_ALLOCATE, Message as StunMessage, MessageType, Setter,
    },
    textattrs::{Nonce, Realm, Username},
};
use turn::proto::{
    PROTO_UDP, evenport::EvenPort, relayaddr::RelayedAddress, reqtrans::RequestedTransport,
};

#[tokio::test]
async fn even_port_without_even_relay_returns_capacity_error_and_preserves_service() {
    assert_relay_request(false, false).await;
}

#[tokio::test]
async fn even_port_with_occupied_even_relay_keeps_odd_allocation_available() {
    assert_relay_request(false, true).await;
}

#[tokio::test]
async fn even_port_with_available_even_relay_succeeds_and_preserves_service() {
    assert_relay_request(true, false).await;
}

async fn assert_relay_request(even_available: bool, occupy_even: bool) {
    let directory = TestDirectory::new();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_address = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_address = udp.local_addr().unwrap();
    let (relay, occupied) = loop {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        if (port % 2 == 0) != even_available {
            continue;
        }
        if occupy_even {
            if let Ok(occupied) = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, port - 1)).await {
                break (socket, Some(occupied));
            }
        } else {
            break (socket, None);
        }
    };
    let relay_address = relay.local_addr().unwrap();
    let min_port = occupied.as_ref().map_or(relay_address.port(), |socket| {
        socket.local_addr().unwrap().port()
    });
    let secret = "bounded-relay-process-test-secret";
    let realm = "bounded-relay-process-test";
    drop((tcp, udp, relay));
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_p2p"))
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &tcp_address.port().to_string(),
            ])
            .env("P2P_TURN_SECRET", secret)
            .env("P2P_TURN_PUBLIC_IP", "127.0.0.1")
            .env("P2P_TURN_BIND_IP", "127.0.0.1")
            .env("P2P_TURN_RELAY_BIND_IP", "127.0.0.1")
            .env("P2P_TURN_PORT", turn_address.port().to_string())
            .env("P2P_TURN_REALM", realm)
            .env("P2P_TURN_TTL_SECONDS", "600")
            .env("P2P_TURN_RELAY_MIN_PORT", min_port.to_string())
            .env("P2P_TURN_RELAY_MAX_PORT", relay_address.port().to_string())
            .env(
                "DATA_DATABASE_URL",
                format!(
                    "sqlite://{}?mode=rwc",
                    directory.0.join("data.db").display()
                ),
            )
            .env("DATA_CACHE_TYPE", "memory")
            .env("DATA_AUTO_MIGRATE", "true")
            .env("DATA_MAX_CONNECTIONS", "3")
            .env("DATA_MIN_CONNECTIONS", "1")
            .env("RUNTIME_DIR", &directory.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            assert!(child.0.try_wait().unwrap().is_none(), "P2P must start");
            // TCP bind 早于 TURN 启动；只有信令完成握手才证明两个服务均已就绪。
            if connect_async(format!("ws://{tcp_address}")).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let credentials = IceServiceConfig::new(
        vec![format!("stun:{turn_address}")],
        vec![format!("turn:{turn_address}?transport=udp")],
        secret.into(),
        600,
    )
    .unwrap()
    .issue_event(7, 0)
    .unwrap()
    .ice_servers
    .remove(1);
    let mut challenge = StunMessage::new();
    challenge
        .build(&[
            Box::new(stun::agent::TransactionId::new()),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
            Box::new(RequestedTransport {
                protocol: PROTO_UDP,
            }),
            Box::new(FINGERPRINT),
        ])
        .unwrap();
    let response = exchange(&socket, turn_address, challenge).await;
    let nonce = Nonce::get_from_as(&response, ATTR_NONCE).unwrap();
    let realm = Realm::get_from_as(&response, ATTR_REALM).unwrap();
    let username = credentials.username.unwrap();
    let integrity = MessageIntegrity::new_long_term_integrity(
        username.clone(),
        realm.text.clone(),
        credentials.credential.unwrap(),
    );
    let requests: &[bool] = if even_available {
        &[true]
    } else {
        &[true, true, false]
    };
    for &even_port in requests {
        let mut request = StunMessage::new();
        let mut attributes: Vec<Box<dyn Setter>> = vec![
            Box::new(stun::agent::TransactionId::new()),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
            Box::new(RequestedTransport {
                protocol: PROTO_UDP,
            }),
            Box::new(Username::new(ATTR_USERNAME, username.clone())),
            Box::new(realm.clone()),
            Box::new(nonce.clone()),
        ];
        if even_port {
            attributes.push(Box::new(EvenPort::default()));
        }
        attributes.push(Box::new(integrity.clone()));
        attributes.push(Box::new(FINGERPRINT));
        request.build(&attributes).unwrap();
        let response = exchange(&socket, turn_address, request).await;
        if even_port && !even_available {
            let mut error = ErrorCodeAttribute::default();
            error.get_from(&response).unwrap();
            assert!(error.code == CODE_INSUFFICIENT_CAPACITY, "{error}");
        } else {
            assert_eq!(response.typ.class, CLASS_SUCCESS_RESPONSE);
            let mut address = RelayedAddress::default();
            address.get_from(&response).unwrap();
            assert_eq!(address.port, relay_address.port());
        }
        let mut binding = StunMessage::new();
        binding
            .build(&[
                Box::new(stun::agent::TransactionId::new()),
                Box::new(BINDING_REQUEST),
            ])
            .unwrap();
        assert_eq!(
            exchange(&socket, turn_address, binding).await.typ,
            BINDING_SUCCESS
        );
    }
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("exhausted EVEN-PORT must not block normal shutdown");
    assert!(UdpSocket::bind(turn_address).await.is_ok());
    assert!(UdpSocket::bind(relay_address).await.is_ok());
    drop(occupied);
}

async fn exchange(
    socket: &UdpSocket,
    server: std::net::SocketAddr,
    request: StunMessage,
) -> StunMessage {
    socket.send_to(&request.raw, server).await.unwrap();
    let mut buffer = [0; 2048];
    let (size, source) =
        tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buffer))
            .await
            .expect("TURN must respond without unbounded port sampling")
            .unwrap();
    assert_eq!(source, server);
    let mut response = StunMessage {
        raw: buffer[..size].to_vec(),
        ..Default::default()
    };
    response.decode().unwrap();
    assert_eq!(response.transaction_id, request.transaction_id);
    response
}
