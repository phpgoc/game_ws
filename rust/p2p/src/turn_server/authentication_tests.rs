use super::*;
use crate::config::IceServiceConfig;
use stun::{
    attributes::{ATTR_NONCE, ATTR_REALM, ATTR_USERNAME},
    error_code::{CODE_BAD_REQUEST, CODE_UNAUTHORIZED, ErrorCodeAttribute},
    fingerprint::FINGERPRINT,
    integrity::MessageIntegrity,
    message::{
        CLASS_ERROR_RESPONSE, CLASS_REQUEST, CLASS_SUCCESS_RESPONSE, Getter, METHOD_ALLOCATE,
        Message, MessageType,
    },
    textattrs::{Nonce, Realm, Username},
};
use turn::proto::{PROTO_UDP, reqtrans::RequestedTransport};

#[tokio::test]
async fn signed_allocation_requires_configured_realm_and_preserves_valid_requests() {
    let config = super::tests::embedded_config();
    let server = start_embedded_turn(&config).await.unwrap();
    let address = server.listen_addr();
    let ice = IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .unwrap();
    let credentials = ice.issue_event(7, 0).unwrap().ice_servers.remove(1);
    let username = credentials.username.unwrap();
    let password = credentials.credential.unwrap();
    let mut wrong_responses = Vec::new();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let nonce = challenge(&socket, address, &config.realm).await;
    // 凭证和 MESSAGE-INTEGRITY 有效，只有 realm 与配置不一致。
    for realm in [
        "another-p2p-realm".to_owned(),
        String::new(),
        config.realm.to_uppercase(),
        format!("{} ", config.realm),
    ] {
        wrong_responses
            .push(allocate(&socket, address, &nonce, &realm, &username, &password).await);
    }
    let manager = server.server.allocations.upgrade().unwrap();
    let rejected_allocations = manager.get_allocations_info(None).await;
    // 同一 socket / nonce 随后仍可按正确 realm 分配，拒绝不能污染五元组。
    let valid = allocate(
        &socket,
        address,
        &nonce,
        &config.realm,
        &username,
        &password,
    )
    .await;
    let allocations = manager.get_allocations_info(None).await;
    drop(manager);
    server.close().await.unwrap();
    assert!(UdpSocket::bind(address).await.is_ok());
    for allocation in allocations.values() {
        assert!(UdpSocket::bind(allocation.relay_addr).await.is_ok());
    }
    for response in wrong_responses {
        assert_eq!(
            response.typ.class, CLASS_ERROR_RESPONSE,
            "a correctly signed request for a different realm must not allocate a relay"
        );
        let mut code = ErrorCodeAttribute::default();
        code.get_from(&response).unwrap();
        // turn 0.17.2 将回调拒绝映射为 400；0.17.4 直接校验 realm 并发回 401。
        if code.code == CODE_UNAUTHORIZED {
            assert_eq!(
                Realm::get_from_as(&response, ATTR_REALM).unwrap().text,
                config.realm
            );
            let challenge = Nonce::get_from_as(&response, ATTR_NONCE).unwrap();
            assert!(!challenge.text.is_empty());
            assert!(challenge.text != nonce.text);
        } else {
            assert!(code.code == CODE_BAD_REQUEST);
        }
    }
    assert!(rejected_allocations.is_empty());
    assert_eq!(valid.typ.class, CLASS_SUCCESS_RESPONSE);
    assert_eq!(
        allocations.len(),
        1,
        "rejected realms must not retain allocations"
    );
}

pub(super) async fn challenge(
    socket: &UdpSocket,
    address: SocketAddr,
    advertised_realm: &str,
) -> Nonce {
    let mut challenge = Message::new();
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
    let response = exchange(socket, address, challenge).await;
    assert_eq!(
        Realm::get_from_as(&response, ATTR_REALM).unwrap().text,
        advertised_realm
    );
    Nonce::get_from_as(&response, ATTR_NONCE).unwrap()
}

pub(super) async fn allocate(
    socket: &UdpSocket,
    address: SocketAddr,
    nonce: &Nonce,
    realm: &str,
    username: &str,
    password: &str,
) -> Message {
    let mut request = Message::new();
    request
        .build(&[
            Box::new(stun::agent::TransactionId::new()),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
            Box::new(RequestedTransport {
                protocol: PROTO_UDP,
            }),
            Box::new(Username::new(ATTR_USERNAME, username.to_owned())),
            Box::new(Realm::new(ATTR_REALM, realm.to_owned())),
            Box::new(nonce.clone()),
            Box::new(MessageIntegrity::new_long_term_integrity(
                username.to_owned(),
                realm.to_owned(),
                password.to_owned(),
            )),
            Box::new(FINGERPRINT),
        ])
        .unwrap();
    exchange(socket, address, request).await
}

async fn exchange(socket: &UdpSocket, address: SocketAddr, request: Message) -> Message {
    socket.send_to(&request.raw, address).await.unwrap();
    let mut buffer = [0; 2048];
    let (size, source) =
        tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buffer))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(source, address);
    let mut response = Message {
        raw: buffer[..size].to_vec(),
        ..Default::default()
    };
    response.decode().unwrap();
    assert_eq!(response.transaction_id, request.transaction_id);
    response
}
