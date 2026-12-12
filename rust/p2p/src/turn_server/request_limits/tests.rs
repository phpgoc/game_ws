use std::{net::IpAddr, time::Duration};

use stun::{
    error_code::ErrorCodeAttribute,
    fingerprint::FINGERPRINT,
    integrity::MessageIntegrity,
    message::{
        CLASS_ERROR_RESPONSE, CLASS_REQUEST, CLASS_SUCCESS_RESPONSE, Getter, METHOD_CHANNEL_BIND,
        METHOD_CREATE_PERMISSION, Message, MessageType, Setter,
    },
};
use tokio::net::UdpSocket;
use turn::proto::{channum::ChannelNumber, peeraddr::PeerAddress};

use super::*;
use crate::{
    config::IceServiceConfig,
    turn_server::{authentication_tests, start_embedded_turn, tests},
};

#[test]
fn per_allocation_limits_count_unique_state_and_bound_timer_recreation() {
    let mut limits = AllocationLimits::new("test-user".into(), "127.0.0.1:3478".parse().unwrap());
    let initial_peers = (1..=MAX_PERMISSION_PEERS_PER_ALLOCATION)
        .map(|last| IpAddr::from([10, 0, 0, last as u8]))
        .collect::<HashSet<_>>();

    for peer in &initial_peers {
        let mutation = permission_mutation(*peer);
        assert!(limits.can_add(&mutation, 1, 0));
        limits.record(mutation, 1, 0);
    }
    assert!(limits.can_add(&permission_mutation(IpAddr::from([10, 0, 0, 1])), 0, 0));
    assert!(!limits.can_add(&permission_mutation(IpAddr::from([10, 0, 1, 1])), 1, 0));

    for offset in 0..MAX_CHANNEL_NUMBERS_PER_ALLOCATION {
        let mutation = channel_mutation(
            ChannelNumber(0x4000 + offset as u16),
            initial_peers.iter().next().copied().unwrap(),
        );
        assert!(limits.can_add(&mutation, 0, 1));
        limits.record(mutation, 0, 1);
    }
    assert!(!limits.can_add(
        &channel_mutation(
            ChannelNumber(0x4000 + MAX_CHANNEL_NUMBERS_PER_ALLOCATION as u16),
            IpAddr::from([10, 0, 0, 1])
        ),
        0,
        1
    ));

    limits.permission_timer_creations = MAX_PERMISSION_TIMER_CREATIONS_PER_ALLOCATION;
    assert!(!limits.can_add(&permission_mutation(IpAddr::from([10, 0, 0, 1])), 1, 0));
    limits.channel_timer_creations = MAX_CHANNEL_TIMER_CREATIONS_PER_ALLOCATION;
    assert!(!limits.can_add(
        &channel_mutation(ChannelNumber(0x4000), IpAddr::from([10, 0, 0, 1])),
        0,
        1
    ));
}

#[tokio::test]
async fn authenticated_permission_and_channel_requests_are_capped_with_signed_486() {
    let config = tests::embedded_config();
    let server = start_embedded_turn(&config).await.unwrap();
    let address = server.listen_addr();
    let ice = IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .unwrap();
    let credentials = ice.issue_event(17, 0).unwrap().ice_servers.remove(1);
    let username = credentials.username.unwrap();
    let password = credentials.credential.unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let nonce = authentication_tests::challenge(&socket, address, &config.realm).await;
    let allocation = authentication_tests::allocate(
        &socket,
        address,
        &nonce,
        &config.realm,
        &username,
        &password,
    )
    .await;
    assert_eq!(allocation.typ.class, CLASS_SUCCESS_RESPONSE);

    // A bad integrity must not consume a peer slot.
    let invalid = exchange(
        &socket,
        address,
        signed_request(
            METHOD_CREATE_PERMISSION,
            &nonce,
            &config.realm,
            &username,
            "wrong-password",
            vec![Box::new(peer_address(100, 3478))],
        ),
    )
    .await;
    assert_eq!(invalid.typ.class, CLASS_ERROR_RESPONSE);

    for peer in 1..=MAX_PERMISSION_PEERS_PER_ALLOCATION {
        let response = exchange(
            &socket,
            address,
            signed_request(
                METHOD_CREATE_PERMISSION,
                &nonce,
                &config.realm,
                &username,
                &password,
                vec![Box::new(peer_address(peer, 3478))],
            ),
        )
        .await;
        assert_eq!(response.typ.class, CLASS_SUCCESS_RESPONSE);
    }

    // Refreshing an existing peer does not consume another permission slot.
    let repeated = exchange(
        &socket,
        address,
        signed_request(
            METHOD_CREATE_PERMISSION,
            &nonce,
            &config.realm,
            &username,
            &password,
            vec![Box::new(peer_address(1, 3478))],
        ),
    )
    .await;
    assert_eq!(repeated.typ.class, CLASS_SUCCESS_RESPONSE);

    // TURN permissions are keyed by peer IP; a second port on the same IP is
    // still the same bounded permission state.
    let same_ip = exchange(
        &socket,
        address,
        signed_request(
            METHOD_CREATE_PERMISSION,
            &nonce,
            &config.realm,
            &username,
            &password,
            vec![Box::new(peer_address(1, 3479))],
        ),
    )
    .await;
    assert_eq!(same_ip.typ.class, CLASS_SUCCESS_RESPONSE);

    let over_limit = exchange(
        &socket,
        address,
        signed_request(
            METHOD_CREATE_PERMISSION,
            &nonce,
            &config.realm,
            &username,
            &password,
            vec![Box::new(peer_address(
                MAX_PERMISSION_PEERS_PER_ALLOCATION + 1,
                3478,
            ))],
        ),
    )
    .await;
    assert_quota_rejection(
        &over_limit,
        METHOD_CREATE_PERMISSION,
        &username,
        &config.realm,
        &password,
    );

    // Channel binds share the permission-peer budget. Reuse one allowed IP with
    // unique ports to isolate the independent channel-number limit.
    for offset in 0..MAX_CHANNEL_NUMBERS_PER_ALLOCATION {
        let response = exchange(
            &socket,
            address,
            signed_request(
                METHOD_CHANNEL_BIND,
                &nonce,
                &config.realm,
                &username,
                &password,
                vec![
                    Box::new(ChannelNumber(0x4000 + offset as u16)),
                    Box::new(peer_address(1, 10_000 + offset as u16)),
                ],
            ),
        )
        .await;
        assert_eq!(response.typ.class, CLASS_SUCCESS_RESPONSE);
    }
    let channel_over_limit = exchange(
        &socket,
        address,
        signed_request(
            METHOD_CHANNEL_BIND,
            &nonce,
            &config.realm,
            &username,
            &password,
            vec![
                Box::new(ChannelNumber(
                    0x4000 + MAX_CHANNEL_NUMBERS_PER_ALLOCATION as u16,
                )),
                Box::new(peer_address(1, 20_000)),
            ],
        ),
    )
    .await;
    assert_quota_rejection(
        &channel_over_limit,
        METHOD_CHANNEL_BIND,
        &username,
        &config.realm,
        &password,
    );

    server.close().await.unwrap();
}

fn permission_mutation(peer: IpAddr) -> Mutation {
    Mutation {
        permission_peers: HashSet::from([peer]),
        channel_binding: None,
    }
}

fn channel_mutation(number: ChannelNumber, ip: IpAddr) -> Mutation {
    Mutation {
        permission_peers: HashSet::from([ip]),
        channel_binding: Some(ChannelBinding {
            number,
            peer: SocketAddr::new(ip, 9_000),
        }),
    }
}

fn peer_address(index: usize, port: u16) -> PeerAddress {
    PeerAddress {
        ip: IpAddr::from([10, 0, (index >> 8) as u8, index as u8]),
        port,
    }
}

fn signed_request(
    method: stun::message::Method,
    nonce: &Nonce,
    realm: &str,
    username: &str,
    password: &str,
    attributes: Vec<Box<dyn Setter>>,
) -> Message {
    let mut setters = vec![
        Box::new(stun::agent::TransactionId::new()) as Box<dyn Setter>,
        Box::new(MessageType::new(method, CLASS_REQUEST)),
        Box::new(Username::new(
            stun::attributes::ATTR_USERNAME,
            username.to_owned(),
        )),
        Box::new(Realm::new(stun::attributes::ATTR_REALM, realm.to_owned())),
        Box::new(nonce.clone()),
    ];
    setters.extend(attributes);
    setters.push(Box::new(MessageIntegrity::new_long_term_integrity(
        username.to_owned(),
        realm.to_owned(),
        password.to_owned(),
    )));
    setters.push(Box::new(FINGERPRINT));
    let mut request = Message::new();
    request.build(&setters).unwrap();
    request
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

fn assert_quota_rejection(
    response: &Message,
    method: stun::message::Method,
    username: &str,
    realm: &str,
    password: &str,
) {
    assert_eq!(response.typ, MessageType::new(method, CLASS_ERROR_RESPONSE));
    let mut error = ErrorCodeAttribute::default();
    error.get_from(response).unwrap();
    assert!(error.code == CODE_ALLOC_QUOTA_REACHED);
    MessageIntegrity::new_long_term_integrity(
        username.to_owned(),
        realm.to_owned(),
        password.to_owned(),
    )
    .check(&mut response.clone())
    .unwrap();
    stun::fingerprint::FINGERPRINT.check(response).unwrap();
}
