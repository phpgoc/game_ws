use super::*;

#[tokio::test]
async fn false_stop_updates_do_not_complete_waiters() {
    let (stop, mut first) = watch::channel(false);
    let mut second = first.clone();
    for _ in 0..3 {
        stop.send(false).unwrap();
        assert!(
            wait_for_stop(&mut first).now_or_never().is_none(),
            "a false update must not stop a connection"
        );
        assert!(
            wait_for_stop(&mut second).now_or_never().is_none(),
            "each cloned receiver must keep waiting"
        );
    }
    stop.send(true).unwrap();
    assert!(wait_for_stop(&mut first).now_or_never().is_some());
    assert!(wait_for_stop(&mut second).now_or_never().is_some());
}

#[tokio::test]
async fn dropped_controller_after_false_update_stops_waiters() {
    let (stop, mut signal) = watch::channel(false);
    stop.send(false).unwrap();
    assert!(wait_for_stop(&mut signal).now_or_never().is_none());
    drop(stop);
    assert!(wait_for_stop(&mut signal).now_or_never().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_stopped_or_closed_controller_skips_readiness_and_releases_listener() {
    for _ in 0..8 {
        for close_controller in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (controller, signal) = watch::channel(!close_controller);
            if close_controller {
                drop(controller);
            }
            let (ready, listening) = std::sync::mpsc::sync_channel(1);

            let stats = tokio::time::timeout(
                Duration::from_secs(2),
                run_p2p_listener_until_stopped_with_options(
                    listener,
                    ice_config(),
                    Duration::from_secs(60),
                    Duration::from_secs(60),
                    signal,
                    Some(ready),
                    P2pRuntimeOptions::default(),
                ),
            )
            .await
            .expect("a pre-stopped listener returns promptly")
            .unwrap();

            assert_eq!(stats.client_count(), 0);
            assert_eq!(stats.room_count().await, 0);
            assert!(matches!(
                listening.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            ));
            let _rebound = TcpListener::bind(address)
                .await
                .expect("a pre-stopped listener releases its socket");
        }
    }
}

#[tokio::test]
async fn false_stop_update_keeps_listener_and_room_usable() {
    let (stop, stats, address, task) = start(P2pRuntimeOptions::default()).await;
    let (mut owner, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut owner, "owner").await;
    joined(&mut owner).await;
    stop.send(false).unwrap();
    // Let both the listener and the existing connection observe this update.
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    assert!(!task.is_finished(), "false must not stop the listener");
    assert_eq!(stats.client_count(), 1);
    assert_eq!(stats.room_count().await, 1);
    let (mut peer, _) = connect_async(format!("ws://{address}")).await.unwrap();
    join(&mut peer, "peer").await;
    joined(&mut peer).await;
    assert_eq!(stats.client_count(), 2);
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    closed(&mut owner).await;
    closed(&mut peer).await;
}
