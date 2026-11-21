use super::*;

#[path = "relay_tests/ipv6.rs"]
mod ipv6;

#[test]
fn literal_relay_addresses_allocate_while_the_blocking_pool_is_busy() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        for listen in ["127.0.0.1:0", "[::1]:0"] {
            for exact_port in [false, true] {
                let reserved = UdpSocket::bind(listen).await.unwrap();
                let address = reserved.local_addr().unwrap();
                let mut config = super::tests::embedded_config();
                config.listen_addr = address;
                config.public_ip = address.ip();
                config.relay_bind_ip = address.ip();
                config.relay_min_port = address.port();
                config.relay_max_port = address.port();
                drop(reserved);
                let (release, wait) = std::sync::mpsc::channel::<()>();
                let (started, ready) = tokio::sync::oneshot::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    let _ = started.send(());
                    let _ = wait.recv();
                });
                ready.await.unwrap();
                let generator = relay_generator(&config);
                let result = tokio::time::timeout(
                    Duration::from_secs(1),
                    generator.allocate_conn(
                        address.is_ipv4(),
                        if exact_port { address.port() } else { 0 },
                    ),
                )
                .await;
                // 无论成功或超时，都先释放专门占用的 blocking worker，避免测试挂住。
                drop(release);
                worker.await.unwrap();
                let (connection, advertised) = result
                    .expect("numeric relay address must not queue a resolver on the blocking pool")
                    .unwrap();
                assert_eq!(advertised, address);
                assert_eq!(connection.local_addr().unwrap(), address);
            }
        }
    });
}

#[tokio::test]
async fn requested_relay_port_inside_range_uses_exact_port_and_does_not_fall_back() {
    let reserved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = reserved.local_addr().unwrap();
    let mut config = super::tests::embedded_config();
    config.relay_min_port = address.port();
    config.relay_max_port = address.port();
    let generator = relay_generator(&config);
    assert!(generator.allocate_conn(true, address.port()).await.is_err());
    drop(reserved);
    let (connection, advertised) = generator.allocate_conn(true, address.port()).await.unwrap();
    assert_eq!(advertised, address);
    assert_eq!(connection.local_addr().unwrap(), address);
}

#[tokio::test]
async fn requested_relay_port_outside_configured_range_is_rejected() {
    let allowed = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let outside = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let outside_address = outside.local_addr().unwrap();
    let mut config = super::tests::embedded_config();
    config.relay_min_port = allowed_port;
    config.relay_max_port = allowed_port;
    drop(outside);
    let result = relay_generator(&config)
        .allocate_conn(true, outside_address.port())
        .await;
    assert!(
        result.is_err(),
        "explicit relay allocation escaped the configured range"
    );
    assert!(UdpSocket::bind(outside_address).await.is_ok());
}

#[tokio::test]
async fn highest_valid_relay_port_is_allocated_without_overflow() {
    let reserved = UdpSocket::bind("127.0.0.1:65535").await.unwrap();
    let mut config = super::tests::embedded_config();
    config.relay_min_port = u16::MAX;
    config.relay_max_port = u16::MAX;
    drop(reserved);
    let allocation =
        tokio::spawn(async move { relay_generator(&config).allocate_conn(true, 0).await })
            .await
            .expect("valid relay range must not panic")
            .unwrap();
    assert_eq!(allocation.1.port(), u16::MAX);
}

#[tokio::test]
async fn ipv6_relay_uses_configured_bind_address_and_public_address() {
    let reserved = UdpSocket::bind("[::1]:0").await.unwrap();
    let address = reserved.local_addr().unwrap();
    let mut config = super::tests::embedded_config();
    config.public_ip = "::1".parse().unwrap();
    config.relay_bind_ip = config.public_ip;
    config.listen_addr = "[::1]:0".parse().unwrap();
    config.relay_min_port = address.port();
    config.relay_max_port = address.port();
    drop(reserved);
    let (connection, advertised) = relay_generator(&config)
        .allocate_conn(false, 0)
        .await
        .unwrap();
    assert_eq!(advertised, address);
    assert_eq!(connection.local_addr().unwrap(), address);
}
