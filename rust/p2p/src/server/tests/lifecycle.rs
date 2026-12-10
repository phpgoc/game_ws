use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_turn_close_releases_udp_before_returning() {
    for _ in 0..16 {
        // 使用独立环回地址，降低其他并行用例复用相同临时端口的干扰。
        let turn = start_embedded_turn(&config("127.0.0.2:0".parse().unwrap()).turn)
            .await
            .unwrap();
        let address = turn.listen_addr();
        turn.close().await.unwrap();
        let rebound = UdpSocket::bind(address).await;
        assert!(
            rebound.is_ok(),
            "close must wait for UDP read loop cleanup: {address}: {rebound:?}"
        );
    }
}

#[tokio::test]
async fn graceful_p2p_stop_releases_tcp_and_turn_before_returning() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let reserved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp = reserved.local_addr().unwrap();
    drop(reserved);
    let (stop, signal) = watch::channel(false);
    let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_p2p_server_on_listener_until_stopped(
        listener,
        config(udp),
        signal,
        ready,
    ));
    tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
        .await
        .unwrap();
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(TcpListener::bind(tcp).await.is_ok());
    assert!(
        UdpSocket::bind(udp).await.is_ok(),
        "P2P stop must wait for TURN socket cleanup"
    );
}

#[tokio::test]
async fn pre_stopped_or_closed_p2p_service_skips_readiness_and_releases_both_sockets() {
    for closed in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = listener.local_addr().unwrap();
        let reserved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp = reserved.local_addr().unwrap();
        drop(reserved);
        let (controller, signal) = watch::channel(!closed);
        if closed {
            drop(controller);
        }
        let (ready, receiver) = std::sync::mpsc::sync_channel(1);

        let stats = tokio::time::timeout(
            Duration::from_secs(2),
            run_p2p_server_on_listener_until_stopped(listener, config(udp), signal, ready),
        )
        .await
        .expect("a pre-stopped P2P service returns promptly")
        .unwrap();

        assert_eq!(stats.client_count(), 0);
        assert_eq!(stats.room_count().await, 0);
        assert!(matches!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(TcpListener::bind(tcp).await.is_ok());
        assert!(UdpSocket::bind(udp).await.is_ok());
    }
}

#[tokio::test]
async fn embedded_turn_close_releases_live_relay_before_returning() {
    use std::sync::Arc;
    use turn::client::{Client, ClientConfig};
    use util::Conn;

    let config = config("127.0.0.1:0".parse().unwrap()).turn;
    let server = start_embedded_turn(&config).await.unwrap();
    let address = server.listen_addr();
    let ice = IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .unwrap();
    let mut clients = Vec::new();
    let mut relays = Vec::new();
    let mut relay_addresses = Vec::new();
    for session_id in 7..10 {
        let event = ice.issue_event(session_id, 0).unwrap();
        let credentials = &event.ice_servers[1];
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(ClientConfig {
            stun_serv_addr: address.to_string(),
            turn_serv_addr: address.to_string(),
            username: credentials.username.clone().unwrap(),
            password: credentials.credential.clone().unwrap(),
            realm: config.realm.clone(),
            software: "turn-shutdown-test".into(),
            rto_in_ms: 0,
            conn: Arc::new(socket),
            vnet: None,
        })
        .await
        .unwrap();
        client.listen().await.unwrap();
        let relay = tokio::time::timeout(Duration::from_secs(2), client.allocate())
            .await
            .unwrap()
            .unwrap();
        relay_addresses.push(relay.local_addr().unwrap());
        clients.push(client);
        relays.push(relay);
    }
    server.close().await.unwrap();
    let rebound_control = UdpSocket::bind(address).await;
    assert!(
        rebound_control.is_ok(),
        "control socket remains bound after close"
    );
    for address in relay_addresses {
        let rebound = UdpSocket::bind(address).await;
        assert!(
            rebound.is_ok(),
            "active relay remains bound after close: {address}: {rebound:?}"
        );
    }
    for client in clients {
        client.close().await.unwrap();
    }
    drop(relays);
}

#[tokio::test]
async fn aborting_p2p_task_releases_tcp_and_turn() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let reserved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp = reserved.local_addr().unwrap();
    drop(reserved);
    let (_stop, signal) = watch::channel(false);
    let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_p2p_server_on_listener_until_stopped(
        listener,
        config(udp),
        signal,
        ready,
    ));
    tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
        .await
        .unwrap();
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let (Ok(_tcp), Ok(_udp)) = (TcpListener::bind(tcp).await, UdpSocket::bind(udp).await)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled P2P task releases both listening sockets");
}

#[tokio::test]
async fn disconnected_ready_receiver_fails_startup_and_releases_sockets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let reserved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp = reserved.local_addr().unwrap();
    drop(reserved);
    let (_stop, signal) = watch::channel(false);
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    drop(receiver);
    let result =
        run_p2p_server_on_listener_until_stopped(listener, config(udp), signal, ready).await;
    let error = match result {
        Ok(_) => panic!("failed readiness notification must fail startup"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("ready"), "{error:#}");
    assert!(TcpListener::bind(tcp).await.is_ok());
    assert!(UdpSocket::bind(udp).await.is_ok());
}

#[tokio::test]
async fn full_ready_channel_does_not_block_runtime_worker() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (sample_stop, signal) = watch::channel(false);
    let (sample_tx, sample_rx) = std::sync::mpsc::sync_channel(1);
    let sample_task = tokio::spawn(run_p2p_server_on_listener_until_stopped(
        listener,
        config("127.0.0.1:0".parse().unwrap()),
        signal,
        sample_tx,
    ));
    let sample_stats = tokio::task::spawn_blocking(move || {
        sample_rx.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    sample_stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), sample_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    assert!(ready.try_send(sample_stats).is_ok());
    // 看服务是否在接收端腾出空间前返回；不以机器负载相关的启动耗时作为判断。
    // 独立线程仅在回归阻塞时兜底释放通道，避免挂住整个测试进程。
    let (finished, completion) = std::sync::mpsc::channel();
    let drain = std::thread::spawn(move || {
        let completed_before_drain = completion.recv_timeout(Duration::from_secs(3)).is_ok();
        receiver.recv().unwrap();
        completed_before_drain
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let (_stop, signal) = watch::channel(false);
    let result = run_p2p_server_on_listener_until_stopped(
        listener,
        config("127.0.0.1:0".parse().unwrap()),
        signal,
        ready,
    )
    .await;
    let _ = finished.send(());
    let completed_before_drain = drain.join().unwrap();
    let error = match result {
        Ok(_) => panic!("full readiness channel must fail startup"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("ready"), "{error:#}");
    assert!(
        completed_before_drain,
        "readiness waited for the receiver to drain a full channel"
    );
    assert!(TcpListener::bind(tcp).await.is_ok());
}
