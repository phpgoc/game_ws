use super::*;
use failure_fixture::Failure;
use std::{
    io::ErrorKind,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::time::{Instant, advance};

async fn wait_for_remaining(remaining: &AtomicUsize, expected: usize) {
    for _ in 0..1_000 {
        if remaining.load(Ordering::Relaxed) == expected {
            return;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(remaining.load(Ordering::Relaxed), expected);
}

#[tokio::test(start_paused = true)]
async fn interrupted_receives_are_retried_without_a_busy_loop() {
    let (server, fail) = failure_fixture::start(&tests::embedded_config()).await;
    let (error, remaining) = Failure::io(ErrorKind::Interrupted, 3);
    fail.send_replace(Some(error));
    wait_for_remaining(&remaining, 2).await;
    for expected in [1, 0] {
        advance(Duration::from_millis(9)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(remaining.load(Ordering::Relaxed), expected + 1);
        advance(Duration::from_millis(1)).await;
        wait_for_remaining(&remaining, expected).await;
    }
    server.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stop_cancels_interrupted_receive_backoff_and_releases_control_socket() {
    let (server, fail) = failure_fixture::start(&tests::embedded_config()).await;
    let address = server.listen_addr();
    let (error, remaining) = Failure::io(ErrorKind::Interrupted, usize::MAX);
    fail.send_replace(Some(error));
    wait_for_remaining(&remaining, usize::MAX - 1).await;
    let before = Instant::now();
    server.close().await.unwrap();
    assert_eq!(Instant::now(), before, "stop must cancel the retry delay");
    assert_eq!(remaining.load(Ordering::Relaxed), usize::MAX - 1);
    UdpSocket::bind(address).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn other_receive_io_errors_still_fail_and_release_control_socket() {
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::NotConnected,
        ErrorKind::WouldBlock,
    ] {
        let (mut server, fail) = failure_fixture::start(&tests::embedded_config()).await;
        let address = server.listen_addr();
        // 先恢复一次 Interrupted，再确认没有把后续真正故障也吞掉。
        let (interrupted, remaining) = Failure::io(ErrorKind::Interrupted, 1);
        fail.send_replace(Some(interrupted));
        wait_for_remaining(&remaining, 0).await;
        let (error, _) = Failure::io(kind, 1);
        fail.send_replace(Some(error));
        tokio::time::timeout(Duration::from_secs(1), server.wait_stopped())
            .await
            .unwrap();
        let error = server.close().await.unwrap_err();
        let source = error.downcast_ref::<util::Error>().unwrap();
        assert!(
            matches!(source, util::Error::Io(error) if error.0.kind() == kind),
            "original I/O kind must be preserved: {error:#}"
        );
        UdpSocket::bind(address).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn udp_connection_reset_does_not_stop_turn_listener() {
    let (server, fail) = failure_fixture::start(&tests::embedded_config()).await;
    let address = server.listen_addr();
    let config = tests::embedded_config();
    let (error, remaining) = Failure::io(ErrorKind::ConnectionReset, 1);
    fail.send_replace(Some(error));
    wait_for_remaining(&remaining, 0).await;

    // 监听器必须能处理 reset 之后真正到达的新数据报，而不只是占着端口。
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let nonce = super::authentication_tests::challenge(&client, address, &config.realm).await;
    assert!(!nonce.text.is_empty());

    assert!(
        std::net::UdpSocket::bind(address).is_err(),
        "a transient UDP receive reset must leave the TURN socket bound"
    );
    server.close().await.unwrap();
    assert!(std::net::UdpSocket::bind(address).is_ok());
}
