use super::*;
use super::{
    authentication_tests::{allocate, challenge},
    nonces::{MAX_NONCES, NONCE_LIFETIME, SWEEP_INTERVAL},
};
use crate::config::IceServiceConfig;
use stun::{
    error_code::{CODE_STALE_NONCE, ErrorCodeAttribute},
    message::{CLASS_ERROR_RESPONSE, CLASS_SUCCESS_RESPONSE, Getter},
};
use tokio::time::Instant;

#[tokio::test]
async fn almost_fresh_full_cache_keeps_batch_headroom_and_recent_challenges_authenticate() {
    let config = super::tests::embedded_config();
    let server = start_embedded_turn(&config).await.unwrap();
    let address = server.listen_addr();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // 等待启动时的首次清理真正执行，避免它随后移除测试刻意放入的过期项。
    server
        .server
        .nonces
        .lock()
        .await
        .insert("startup-sweep".into(), Instant::now() - NONCE_LIFETIME);
    tokio::time::timeout(Duration::from_secs(2), async {
        while server
            .server
            .nonces
            .lock()
            .await
            .contains_key("startup-sweep")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("initial nonce maintenance runs before the full-cache scenario");
    let recent = challenge(&socket, address, &config.realm).await;
    let now = Instant::now();
    {
        let mut entries = server.server.nonces.lock().await;
        // 只有一项过期。不能只释放一个槽，否则下一条挑战又触发一次满表扫描。
        entries.insert("expired".into(), now - NONCE_LIFETIME);
        for index in 0..MAX_NONCES - 2 {
            entries.insert(format!("reserved-{index}"), now - Duration::from_secs(1));
        }
        assert_eq!(entries.len(), MAX_NONCES);
    }
    let newest = challenge(&socket, address, &config.realm).await;
    {
        let entries = server.server.nonces.lock().await;
        assert!(
            entries.len() <= MAX_NONCES * 3 / 4 + 1,
            "one fresh challenge must leave batch headroom even with only one expired entry; got {} entries",
            entries.len()
        );
        assert!(!entries.contains_key("expired"));
        assert!(entries.contains_key(&recent.text));
        assert!(entries.contains_key(&newest.text));
    }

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
    let allocated = allocate(
        &socket,
        address,
        &recent,
        &config.realm,
        &credentials.username.unwrap(),
        &credentials.credential.unwrap(),
    )
    .await;
    assert_eq!(allocated.typ.class, CLASS_SUCCESS_RESPONSE);
    server.close().await.unwrap();
}

#[tokio::test]
async fn abandoned_udp_challenges_are_bounded_and_evicted_clients_can_retry() {
    let config = super::tests::embedded_config();
    let server = start_embedded_turn(&config).await.unwrap();
    let address = server.listen_addr();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let first = challenge(&socket, address, &config.realm).await;
    let mut latest = first.clone();
    for _ in 0..MAX_NONCES + 2 {
        latest = challenge(&socket, address, &config.realm).await;
    }
    {
        let entries = server.server.nonces.lock().await;
        assert!(
            entries.len() <= MAX_NONCES,
            "abandoned challenges must not grow without bound"
        );
        assert!(!entries.contains_key(&first.text));
        assert!(entries.contains_key(&latest.text));
    }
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
    let password = credentials.credential.unwrap();
    let stale = allocate(
        &socket,
        address,
        &first,
        &config.realm,
        &username,
        &password,
    )
    .await;
    assert_eq!(stale.typ.class, CLASS_ERROR_RESPONSE);
    let mut code = ErrorCodeAttribute::default();
    code.get_from(&stale).unwrap();
    assert!(code.code == CODE_STALE_NONCE);
    let refreshed = challenge(&socket, address, &config.realm).await;
    let allocated = allocate(
        &socket,
        address,
        &refreshed,
        &config.realm,
        &username,
        &password,
    )
    .await;
    assert_eq!(allocated.typ.class, CLASS_SUCCESS_RESPONSE);
    server.close().await.unwrap();
    assert!(UdpSocket::bind(address).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn idle_server_reclaims_expired_nonces_without_another_datagram() {
    let config = super::tests::embedded_config();
    let server = start_embedded_turn(&config).await.unwrap();
    let entries = server.server.nonces.clone();
    tokio::task::yield_now().await;
    let now = Instant::now();
    entries.lock().await.extend([
        ("expired".to_owned(), now - NONCE_LIFETIME),
        ("recent".to_owned(), now),
    ]);
    tokio::time::advance(SWEEP_INTERVAL).await;
    tokio::task::yield_now().await;
    {
        let entries = entries.lock().await;
        assert!(!entries.contains_key("expired"));
        assert!(entries.contains_key("recent"));
    }
    server.close().await.unwrap();
}

#[tokio::test]
async fn live_allocation_keeps_relaying_after_its_original_nonce_is_evicted() {
    use turn::client::{Client, ClientConfig};

    let config = super::tests::embedded_config();
    let server = start_embedded_turn(&config).await.unwrap();
    let address = server.listen_addr();
    let credentials = IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .unwrap()
    .issue_event(8, 0)
    .unwrap()
    .ice_servers
    .remove(1);
    let client = Client::new(ClientConfig {
        stun_serv_addr: address.to_string(),
        turn_serv_addr: address.to_string(),
        username: credentials.username.unwrap(),
        password: credentials.credential.unwrap(),
        realm: config.realm.clone(),
        software: "nonce-capacity-relay-test".into(),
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
    let original: Vec<_> = server.server.nonces.lock().await.keys().cloned().collect();
    assert_eq!(original.len(), 1);
    let challenges = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for _ in 0..MAX_NONCES + 2 {
        challenge(&challenges, address, &config.realm).await;
    }
    assert!(!server.server.nonces.lock().await.contains_key(&original[0]));

    // 真实客户端用已淘汰的 nonce 创建权限，须能处理 438 后继续双向收发。
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_address = peer.local_addr().unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        relay.send_to(b"outbound", peer_address),
    )
    .await
    .unwrap()
    .unwrap();
    let mut buffer = [0; 64];
    let (size, source) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buffer[..size], b"outbound");
    assert_eq!(source, relay.local_addr().unwrap());
    peer.send_to(b"inbound", source).await.unwrap();
    let (size, source) = tokio::time::timeout(Duration::from_secs(2), relay.recv_from(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buffer[..size], b"inbound");
    assert_eq!(source, peer_address);
    relay.close().await.unwrap();
    client.close().await.unwrap();
    drop(relay);
    server.close().await.unwrap();
}
