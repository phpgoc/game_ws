use super::*;

async fn invalid_timing(idle_timeout: Duration, heartbeat_interval: Duration, expected: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_stop, signal) = watch::channel(false);
    let (ready, ready_rx) = std::sync::mpsc::sync_channel(1);
    let mut task = tokio::spawn(run_p2p_listener_until_stopped_with_options(
        listener,
        ice_config(),
        idle_timeout,
        heartbeat_interval,
        signal,
        Some(ready),
        P2pRuntimeOptions::default(),
    ));
    let result = tokio::time::timeout(Duration::from_secs(2), &mut task).await;
    if result.is_err() {
        task.abort();
        let _ = task.await;
    }
    let result = result
        .expect("invalid timing must fail before accepting any connections")
        .unwrap();
    let error = match result {
        Ok(_) => panic!("invalid timing must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains(expected),
        "unexpected error: {error}"
    );
    assert!(matches!(
        ready_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    assert!(TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn zero_heartbeat_is_rejected_before_readiness() {
    invalid_timing(
        Duration::from_secs(60),
        Duration::ZERO,
        "heartbeat_interval",
    )
    .await;
}

#[tokio::test]
async fn zero_idle_timeout_is_rejected_before_readiness() {
    invalid_timing(Duration::ZERO, Duration::from_secs(60), "idle_timeout").await;
}

#[tokio::test]
async fn overflowing_heartbeat_is_rejected_before_readiness_and_accepting_clients() {
    invalid_timing(Duration::from_secs(60), Duration::MAX, "heartbeat_interval").await;
}

#[tokio::test]
async fn overflowing_idle_timeout_is_rejected_before_readiness_and_accepting_clients() {
    invalid_timing(Duration::MAX, Duration::from_secs(60), "idle_timeout").await;
}

#[tokio::test]
async fn idle_timeout_too_short_for_positive_heartbeat_is_rejected() {
    invalid_timing(
        Duration::from_nanos(1),
        Duration::from_nanos(1),
        "idle_timeout is too short for a positive heartbeat interval",
    )
    .await;
}

#[test]
fn heartbeat_interval_is_capped_to_half_the_idle_timeout() {
    assert_eq!(
        super::super::effective_heartbeat_interval(
            Duration::from_secs(20),
            Duration::from_secs(180)
        ),
        Duration::from_secs(20)
    );
    assert_eq!(
        super::super::effective_heartbeat_interval(
            Duration::from_secs(60),
            Duration::from_secs(60)
        ),
        Duration::from_secs(30)
    );
    assert_eq!(
        super::super::effective_heartbeat_interval(Duration::from_secs(5), Duration::from_secs(30)),
        Duration::from_secs(5)
    );
}

#[tokio::test]
async fn positive_representable_timing_remains_valid() {
    for (idle_timeout, heartbeat_interval) in [
        (Duration::from_nanos(2), Duration::from_nanos(1)),
        (
            Duration::from_secs(48 * 60 * 60),
            Duration::from_secs(24 * 60 * 60),
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, signal) = watch::channel(false);
        let (ready, receiver) = std::sync::mpsc::sync_channel(1);
        let task = tokio::spawn(run_p2p_listener_until_stopped_with_options(
            listener,
            ice_config(),
            idle_timeout,
            heartbeat_interval,
            signal,
            Some(ready),
            P2pRuntimeOptions::default(),
        ));
        let stats = tokio::task::spawn_blocking(move || {
            receiver.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(stats.client_count(), 0);
        assert_eq!(stats.room_count().await, 0);
        stop.send(true).unwrap();
        let stopped = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stopped.client_count(), 0);
        assert!(TcpStream::connect(address).await.is_err());
    }
}
