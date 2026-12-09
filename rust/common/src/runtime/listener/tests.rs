use super::*;
use crate::runtime::{runtime_stop_channel, tests::TestHandler};
use std::time::Duration;

async fn bind(port: Option<u16>) -> anyhow::Result<GameRegistryListener> {
    GameRegistryListener::bind(
        "prepared-listener-test",
        Duration::from_secs(60),
        Some("127.0.0.1".into()),
        port,
    )
    .await
}

async fn bind_ephemeral() -> GameRegistryListener {
    let reservation = loop {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        if listener.local_addr().unwrap().port() > 9000 {
            break listener;
        }
    };
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    bind(Some(port)).await.unwrap()
}

#[tokio::test]
async fn automatically_selected_port_is_held_without_a_probe_gap() {
    let prepared = bind(None).await.unwrap();
    let address = prepared.listener.local_addr().unwrap();
    assert!(address.port() > 9000);
    assert!(TcpListener::bind(address).await.is_err());
}

#[tokio::test]
async fn prepared_listener_retains_its_port_and_drop_releases_it() {
    let prepared = bind_ephemeral().await;
    let address = prepared.listener.local_addr().unwrap();
    assert!(address.port() > 9000);
    assert!(TcpListener::bind(address).await.is_err());
    let competing = bind(Some(address.port())).await;
    assert!(competing.is_err());
    assert!(format!("{:#}", competing.err().unwrap()).contains(&address.to_string()));
    drop(prepared);
    let _rebound = TcpListener::bind(address).await.unwrap();
}

#[tokio::test]
async fn prepared_listener_serves_websocket_on_the_same_socket() {
    let prepared = bind_ephemeral().await;
    let address = prepared.listener.local_addr().unwrap();
    let (stop, signal) = runtime_stop_channel();
    let mut registry = GameRegistry::new();
    registry.register(TestHandler).unwrap();
    let runtime = tokio::spawn(prepared.run_until_stopped(registry, signal));
    let (mut client, _) = tokio::time::timeout(
        Duration::from_secs(2),
        tokio_tungstenite::connect_async(format!("ws://{address}")),
    )
    .await
    .unwrap()
    .unwrap();
    client.close(None).await.unwrap();
    stop.stop();
    let stats = tokio::time::timeout(Duration::from_secs(2), runtime)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.listen_addr(), address);
    assert_eq!(stats.client_count().await, 0);
    let _rebound = TcpListener::bind(address).await.unwrap();
}

#[tokio::test]
async fn buffered_stop_and_empty_registry_release_prepared_listeners() {
    for empty in [false, true] {
        let prepared = bind_ephemeral().await;
        let address = prepared.listener.local_addr().unwrap();
        let (stop, signal) = runtime_stop_channel();
        stop.stop();
        let mut registry = GameRegistry::new();
        if !empty {
            registry.register(TestHandler).unwrap();
        }
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            prepared.run_until_stopped(registry, signal),
        )
        .await
        .unwrap();
        if empty {
            assert!(
                result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("registry is empty")
            );
        } else {
            assert_eq!(result.unwrap().listen_addr(), address);
        }
        let _rebound = TcpListener::bind(address).await.unwrap();
    }
}

#[tokio::test]
async fn invalid_configuration_does_not_reserve_a_port() {
    for port in [0, 9000] {
        let error = bind(Some(port)).await.err().unwrap();
        assert!(error.to_string().contains("port must be > 9000"));
    }
    for idle_timeout in [Duration::ZERO, Duration::from_nanos(1), Duration::MAX] {
        let error = GameRegistryListener::bind(
            "invalid-timing",
            idle_timeout,
            Some("127.0.0.1".into()),
            None,
        )
        .await
        .err()
        .unwrap();
        assert!(error.to_string().contains("idle_timeout"));
    }
}

#[tokio::test]
async fn prepared_listener_defaults_leave_idle_timeout_margin() {
    for (idle_timeout, expected) in [
        (Duration::from_secs(1), Duration::from_millis(500)),
        (Duration::from_secs(60), Duration::from_secs(20)),
    ] {
        let prepared = GameRegistryListener::bind(
            "default-heartbeat-test",
            idle_timeout,
            Some("127.0.0.1".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(prepared.config.heartbeat_interval, expected);
    }
}
