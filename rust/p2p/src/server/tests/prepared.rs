use super::*;

const BINDING_REQUEST: [u8; 20] = [
    0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
];

#[tokio::test]
async fn prepared_listener_holds_both_ports_without_starting_services_and_drop_releases_them() {
    let config = isolated_config(22);
    let prepared = P2pServerListener::bind(
        &config.turn.listen_addr.to_string(),
        config,
        P2pRuntimeOptions::default(),
    )
    .await
    .unwrap();
    let tcp = prepared.listener.local_addr().unwrap();
    let turn = prepared.turn_listener.listen_addr();
    assert!(TcpListener::bind(tcp).await.is_err());
    assert!(UdpSocket::bind(turn).await.is_err());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            tokio_tungstenite::connect_async(format!("ws://{tcp}")),
        )
        .await
        .is_err(),
        "prepared TCP must not serve WebSocket before initialization completes",
    );
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.send_to(&BINDING_REQUEST, turn).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), client.recv(&mut [0; 128]))
            .await
            .is_err(),
        "prepared TURN must not start a receive task",
    );
    drop(prepared);
    let _tcp = TcpListener::bind(tcp)
        .await
        .expect("drop releases prepared TCP");
    let _turn = UdpSocket::bind(turn)
        .await
        .expect("drop releases prepared TURN");
}

#[tokio::test]
async fn cancelling_unpolled_activation_releases_prepared_sockets() {
    let config = isolated_config(23);
    let prepared = P2pServerListener::bind(
        &config.turn.listen_addr.to_string(),
        config,
        P2pRuntimeOptions::default(),
    )
    .await
    .unwrap();
    let tcp = prepared.listener.local_addr().unwrap();
    let turn = prepared.turn_listener.listen_addr();
    let (_stop, signal) = watch::channel(false);
    drop(prepared.run_until_stopped(signal));
    let _tcp = TcpListener::bind(tcp)
        .await
        .expect("unpolled activation releases TCP");
    let _turn = UdpSocket::bind(turn)
        .await
        .expect("unpolled activation releases TURN");
}

#[tokio::test]
async fn activation_serves_the_reserved_ports_and_stop_releases_them() {
    let config = isolated_config(24);
    let prepared = P2pServerListener::bind(
        &config.turn.listen_addr.to_string(),
        config,
        P2pRuntimeOptions::default(),
    )
    .await
    .unwrap();
    let tcp = prepared.listener.local_addr().unwrap();
    let turn = prepared.turn_listener.listen_addr();
    let event = prepared.ice.issue_event(7, 0).unwrap();
    assert_eq!(event.ice_servers[0].urls, [format!("stun:{turn}")]);
    assert_eq!(
        event.ice_servers[1].urls,
        [format!("turn:{turn}?transport=udp")]
    );
    let (stop, signal) = watch::channel(false);
    let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(prepared.run_with_ready(signal, Some(ready)));
    tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
        .await
        .unwrap();
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(2),
        tokio_tungstenite::connect_async(format!("ws://{tcp}")),
    )
    .await
    .unwrap()
    .unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.send_to(&BINDING_REQUEST, turn).await.unwrap();
    let mut response = [0; 128];
    let (length, peer) =
        tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut response))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(peer, turn);
    assert!(length >= 20);
    assert_eq!(&response[..2], &[1, 1]);
    assert_eq!(&response[8..20], &BINDING_REQUEST[8..20]);
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _tcp = TcpListener::bind(tcp)
        .await
        .expect("stop releases reserved TCP");
    let _turn = UdpSocket::bind(turn)
        .await
        .expect("stop releases reserved TURN");
    drop(socket);
}
