use super::*;
use crate::turn_server::failure_fixture::{self, Failure};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use turn::client::{Client, ClientConfig};
use util::Conn;

#[tokio::test]
async fn turn_receive_failure_stops_signaling_and_releases_live_relay() {
    assert_turn_failure(Failure::Receive, "injected TURN receive failure", false).await;
}

#[tokio::test]
async fn turn_panic_stops_signaling_and_releases_live_relay() {
    assert_turn_failure(Failure::Panic, "TURN receive loop panicked", false).await;
}

#[tokio::test]
async fn turn_receive_failure_stops_signaling_before_cleanup_finishes() {
    assert_turn_failure(Failure::Receive, "injected TURN receive failure", true).await;
}

#[tokio::test]
async fn turn_panic_stops_signaling_before_cleanup_finishes() {
    assert_turn_failure(Failure::Panic, "TURN receive loop panicked", true).await;
}

#[tokio::test]
async fn signaling_failure_preserves_turn_cleanup_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let config = config("127.0.0.1:0".parse().unwrap());
    let (turn, fail) = failure_fixture::start(&config.turn).await;
    let udp = turn.listen_addr();
    let ice = config.ice_for_bound_turn(udp).unwrap();
    fail.send_replace(Some(Failure::ClosePanic));
    let (_stop, signal) = watch::channel(false);
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    drop(receiver);

    let error = match super::super::supervision::run(
        listener,
        ice,
        P2pRuntimeOptions::default(),
        signal,
        Some(ready),
        turn,
    )
    .await
    {
        Ok(_) => panic!("disconnected readiness receiver must fail startup"),
        Err(error) => error,
    };
    let message = format!("{error:#}");
    assert!(
        message.contains("ready receiver is disconnected"),
        "{message}"
    );
    assert!(message.contains("TURN cleanup also failed"), "{message}");
    assert!(
        message.contains("TURN transport cleanup failed in 1 call(s)"),
        "{message}"
    );
    assert!(!message.contains("private-turn-close-failure"), "{message}");
    assert!(TcpListener::bind(tcp).await.is_ok());
    assert!(UdpSocket::bind(udp).await.is_ok());
}

async fn assert_turn_failure(failure: Failure, expected: &str, pause_cleanup: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let config = config("127.0.0.1:0".parse().unwrap());
    let (turn, fail, cleanup) = if pause_cleanup {
        let (turn, fail, closing, release) =
            failure_fixture::start_with_paused_cleanup(&config.turn).await;
        (turn, fail, Some((closing, release)))
    } else {
        let (turn, fail) = failure_fixture::start(&config.turn).await;
        (turn, fail, None)
    };
    let udp = turn.listen_addr();
    let ice = config.ice_for_bound_turn(udp).unwrap();
    let credentials = ice.issue_event(7, 0).unwrap().ice_servers.remove(1);
    let (_stop, signal) = watch::channel(false);
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(crate::lifecycle::run_owned(
        move |signal| {
            super::super::supervision::run(
                listener,
                ice,
                P2pRuntimeOptions::default(),
                signal,
                Some(ready),
                turn,
            )
        },
        signal,
    ));
    let stats =
        tokio::task::spawn_blocking(move || receiver.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let (mut peer, _) = connect_async(format!("ws://{tcp}")).await.unwrap();
    peer.send(Message::Text(
        serde_json::json!({
            "route": share_type_public::P2pRoutes::JOIN as i32,
            "data": {"game": "quoridor", "room": "turn-failure", "name": "owner"},
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = peer.next().await.unwrap().unwrap() {
                let response: serde_json::Value = serde_json::from_str(&text).unwrap();
                if response["route"] == share_type_public::P2pRoutes::JOIN as i32 {
                    assert_eq!(
                        response["code"],
                        share_type_public::WsResponseCode::JOINED as i32
                    );
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(stats.client_count(), 1);
    assert_eq!(stats.room_count().await, 1);
    let client = Client::new(ClientConfig {
        stun_serv_addr: udp.to_string(),
        turn_serv_addr: udp.to_string(),
        username: credentials.username.unwrap(),
        password: credentials.credential.unwrap(),
        realm: config.turn.realm,
        software: "turn-supervision-test".into(),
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
    let relay_addr = relay.local_addr().unwrap();
    fail.send_replace(Some(failure));
    let mut stopped_before_cleanup = true;
    if let Some((closing, release)) = cleanup {
        tokio::time::timeout(Duration::from_secs(2), closing.notified())
            .await
            .unwrap();
        // 清理屏障保留 UDP 端口；信令必须独立停止、退房，完整服务仍需等待清理。
        stopped_before_cleanup = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if stats.client_count() == 0
                    && stats.room_count().await == 0
                    && TcpListener::bind(tcp).await.is_ok()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        assert!(
            !task.is_finished(),
            "service must still wait for TURN cleanup"
        );
        assert!(UdpSocket::bind(udp).await.is_err());
        assert!(UdpSocket::bind(relay_addr).await.is_err());
        release.send_replace(true);
    }
    let result = tokio::time::timeout(Duration::from_secs(3), task).await;
    // 先验证服务端退出和端口释放，再关闭客户端，避免客户端清理掩盖服务端泄漏。
    let released = if let Ok(Ok(Err(_))) = &result {
        TcpListener::bind(tcp).await.is_ok()
            && UdpSocket::bind(udp).await.is_ok()
            && UdpSocket::bind(relay_addr).await.is_ok()
    } else {
        false
    };
    client.close().await.unwrap();
    drop(relay);
    let error = match result
        .expect("TURN failure must stop the service without an external signal")
        .unwrap()
    {
        Ok(_) => panic!("unexpected TURN exit must fail the service"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains(expected),
        "original TURN failure must be preserved: {error:#}"
    );
    assert!(
        released,
        "TCP, TURN control and relay ports must be released before returning"
    );
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
    assert!(
        stopped_before_cleanup,
        "TURN failure must stop signaling before TURN cleanup completes"
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(Ok(frame)) = peer.next().await {
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await
    .expect("TURN failure closes signaling peers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_failure_before_signaling_startup_skips_readiness_and_releases_sockets() {
    for (failure, expected) in [
        (Failure::Receive, "injected TURN receive failure"),
        (Failure::Panic, "TURN receive loop panicked"),
    ] {
        for _ in 0..32 {
            assert_turn_failure_before_startup(failure.clone(), expected).await;
        }
    }
}

async fn assert_turn_failure_before_startup(failure: Failure, expected: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp = listener.local_addr().unwrap();
    let config = config("127.0.0.1:0".parse().unwrap());
    let (mut turn, fail) = failure_fixture::start(&config.turn).await;
    let udp = turn.listen_addr();
    let ice = config.ice_for_bound_turn(udp).unwrap();
    fail.send_replace(Some(failure));
    tokio::time::timeout(Duration::from_secs(2), turn.wait_stopped())
        .await
        .unwrap();
    // 重复等待不得消费已完成的 JoinHandle 或丢失故障。
    tokio::time::timeout(Duration::from_secs(1), turn.wait_stopped())
        .await
        .unwrap();
    let (_stop, signal) = watch::channel(false);
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    let error = match super::super::supervision::run(
        listener,
        ice,
        P2pRuntimeOptions::default(),
        signal,
        Some(ready),
        turn,
    )
    .await
    {
        Ok(_) => panic!("a TURN failure before startup must fail the service"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains(expected),
        "the failed TURN service remains the startup failure: {error:#}"
    );
    assert!(matches!(
        receiver.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    assert!(TcpListener::bind(tcp).await.is_ok());
    assert!(UdpSocket::bind(udp).await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_failure_before_startup_releases_tcp_without_readiness_while_udp_cleanup_waits() {
    for (failure, expected) in [
        (Failure::Receive, "injected TURN receive failure"),
        (Failure::Panic, "TURN receive loop panicked"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = listener.local_addr().unwrap();
        let config = config("127.0.0.1:0".parse().unwrap());
        let (mut turn, fail, closing, release) =
            failure_fixture::start_with_paused_cleanup(&config.turn).await;
        let udp = turn.listen_addr();
        let ice = config.ice_for_bound_turn(udp).unwrap();
        fail.send_replace(Some(failure));
        tokio::time::timeout(Duration::from_secs(2), turn.wait_stopped())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), closing.notified())
            .await
            .unwrap();
        let (_stop, signal) = watch::channel(false);
        let (ready, receiver) = std::sync::mpsc::sync_channel(1);
        let task = tokio::spawn(super::super::supervision::run(
            listener,
            ice,
            P2pRuntimeOptions::default(),
            signal,
            Some(ready),
            turn,
        ));
        let rebound = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(listener) = TcpListener::bind(tcp).await {
                    break listener;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let readiness = receiver.try_recv();
        let returned_early = task.is_finished();
        let udp_still_held = UdpSocket::bind(udp).await.is_err();
        // 先释放故障屏障再断言，回归失败也不能遗留等待中的清理任务。
        release.send_replace(true);
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        let error = match result {
            Ok(_) => panic!("TURN failure must fail the service"),
            Err(error) => error,
        };
        assert!(
            rebound.is_ok(),
            "failed startup must stop TCP before TURN cleanup finishes"
        );
        assert!(matches!(
            readiness,
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(!returned_early, "service must wait for TURN cleanup");
        assert!(udp_still_held);
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        let _rebound_udp = UdpSocket::bind(udp).await.unwrap();
    }
}
