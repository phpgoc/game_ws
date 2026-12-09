use super::*;
use crate::runtime::GameRegistry;
use std::time::Duration;

struct UninitializedHandler;

#[test]
fn representable_positive_timing_remains_valid() {
    for (idle_timeout, heartbeat_interval) in [
        (Duration::from_nanos(2), Duration::from_nanos(1)),
        (
            Duration::from_secs(48 * 60 * 60),
            Duration::from_secs(24 * 60 * 60),
        ),
    ] {
        RuntimeConfig {
            service_name: "valid-timing-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout,
            heartbeat_interval,
        }
        .validate()
        .unwrap();
    }
}

#[test]
fn heartbeat_interval_is_capped_to_leave_idle_timeout_margin() {
    assert_eq!(
        super::super::default_heartbeat_interval(Duration::from_secs(120)),
        Duration::from_secs(20)
    );
    assert_eq!(
        super::super::default_heartbeat_interval(Duration::from_secs(30)),
        Duration::from_secs(15)
    );
    assert_eq!(
        super::super::default_heartbeat_interval(Duration::from_nanos(1)),
        Duration::ZERO
    );
    assert_eq!(
        super::super::effective_heartbeat_interval(
            Duration::from_secs(60),
            Duration::from_secs(30)
        ),
        Duration::from_secs(15)
    );
    assert_eq!(
        super::super::effective_heartbeat_interval(Duration::from_secs(5), Duration::from_secs(30)),
        Duration::from_secs(5)
    );
    assert_eq!(
        super::super::effective_heartbeat_interval(
            Duration::from_secs(60),
            Duration::from_secs(600)
        ),
        Duration::from_secs(60)
    );
}

impl GameHandler for UninitializedHandler {
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        DefaultHookHandler.build_game_state()
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        DefaultHookHandler.build_room_settings()
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn set_context(&mut self, _: super::super::SessionSenders, _: Arc<Mutex<RoomService>>) {
        panic!("invalid timing must fail before initializing the game context");
    }

    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        panic!("invalid timing must fail before receiving requests");
    }
}

async fn assert_invalid_timing(
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    expected: &str,
    occupied_port: bool,
) {
    let occupied = if occupied_port {
        Some(TcpListener::bind("127.0.0.1:0").await.unwrap())
    } else {
        None
    };
    let listen_addr = occupied
        .as_ref()
        .map(|listener| listener.local_addr().unwrap().to_string())
        .unwrap_or_else(|| "127.0.0.1:0".into());
    let (_stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "invalid-timing-test",
            listen_addr,
            idle_timeout,
            heartbeat_interval,
        },
        UninitializedHandler,
        signal,
        ready_tx,
    );
    let result = tokio::time::timeout(Duration::from_secs(1), runtime)
        .await
        .expect("invalid timing must fail without waiting for a stop signal");
    let error = match result {
        Ok(_) => panic!("invalid {expected} must fail before reporting ready"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains(expected),
        "expected {expected} validation before binding the listener: {error:#}"
    );
    assert!(matches!(
        ready_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn zero_heartbeat_is_rejected_before_readiness() {
    assert_invalid_timing(
        Duration::from_secs(60),
        Duration::ZERO,
        "heartbeat_interval",
        false,
    )
    .await;
}

#[tokio::test]
async fn zero_idle_timeout_is_rejected_before_readiness() {
    assert_invalid_timing(
        Duration::ZERO,
        Duration::from_secs(60),
        "idle_timeout",
        false,
    )
    .await;
}

#[tokio::test]
async fn idle_timeout_too_short_for_heartbeat_is_rejected_before_binding_and_context() {
    for occupied in [false, true] {
        assert_invalid_timing(
            Duration::from_nanos(1),
            Duration::from_nanos(1),
            "idle_timeout is too short for a positive heartbeat interval",
            occupied,
        )
        .await;
    }
}

#[tokio::test]
async fn invalid_heartbeat_is_rejected_before_binding_tcp() {
    assert_invalid_timing(
        Duration::from_secs(60),
        Duration::ZERO,
        "heartbeat_interval",
        true,
    )
    .await;
}

#[tokio::test]
async fn invalid_idle_timeout_is_rejected_before_binding_tcp() {
    assert_invalid_timing(
        Duration::ZERO,
        Duration::from_secs(60),
        "idle_timeout",
        true,
    )
    .await;
}

#[tokio::test]
async fn overflowing_heartbeat_is_rejected_before_context_and_readiness() {
    assert_invalid_timing(
        Duration::from_secs(60),
        Duration::MAX,
        "heartbeat_interval",
        false,
    )
    .await;
}

#[tokio::test]
async fn overflowing_idle_timeout_is_rejected_before_binding_tcp() {
    assert_invalid_timing(Duration::MAX, Duration::from_secs(60), "idle_timeout", true).await;
}

#[tokio::test]
async fn multi_game_runtime_rejects_invalid_timing_before_context_and_readiness() {
    for (idle_timeout, heartbeat_interval, expected) in [
        (Duration::ZERO, Duration::from_secs(60), "idle_timeout"),
        (Duration::MAX, Duration::from_secs(60), "idle_timeout"),
        (Duration::from_secs(60), Duration::MAX, "heartbeat_interval"),
        (
            Duration::from_secs(60),
            Duration::ZERO,
            "heartbeat_interval",
        ),
    ] {
        let mut registry = GameRegistry::new();
        registry.register(UninitializedHandler).unwrap();
        let (_stop, signal) = runtime_stop_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            crate::run_multi_game_runtime_until_stopped_with_ready(
                RuntimeConfig {
                    service_name: "invalid-multi-timing-test",
                    listen_addr: "127.0.0.1:0".into(),
                    idle_timeout,
                    heartbeat_interval,
                },
                registry,
                signal,
                ready_tx,
            ),
        )
        .await
        .expect("invalid multi-game timing must fail promptly");
        let error = match result {
            Ok(_) => panic!("invalid {expected} must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains(expected), "{error:#}");
        assert!(matches!(
            ready_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }
}

#[tokio::test]
async fn disconnected_ready_receiver_fails_startup() {
    let (stop, signal) = runtime_stop_channel();
    stop.stop();
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    drop(receiver);
    let result = crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "disconnected-ready-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        DefaultHookHandler,
        signal,
        ready,
    )
    .await;
    let error = match result {
        Ok(_) => panic!("failed readiness notification must fail startup"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("ready"), "{error:#}");
}

#[tokio::test]
async fn full_ready_channel_fails_without_blocking_runtime_worker() {
    let config = RuntimeConfig {
        service_name: "full-ready-test",
        listen_addr: "127.0.0.1:0".into(),
        idle_timeout: Duration::from_secs(60),
        heartbeat_interval: Duration::from_secs(60),
    };
    let (stop, signal) = runtime_stop_channel();
    stop.stop();
    let sample = run_room_runtime_until_stopped(config.clone(), DefaultHookHandler, signal)
        .await
        .unwrap();
    let (ready, receiver) = std::sync::mpsc::sync_channel(1);
    assert!(ready.try_send(sample).is_ok());
    let (finished, completion) = std::sync::mpsc::sync_channel(1);
    let drain = std::thread::spawn(move || {
        // 正确实现先返回满队列错误，再通知本线程读取。若错误地阻塞发送，
        // 独立线程超时后仍会排空通道，让测试以返回结果失败而不是挂死。
        let _ = completion.recv_timeout(Duration::from_secs(5));
        receiver.recv().unwrap();
    });
    let (stop, signal) = runtime_stop_channel();
    stop.stop();
    let result =
        crate::run_room_runtime_until_stopped_with_ready(config, DefaultHookHandler, signal, ready)
            .await;
    let _ = finished.send(());
    drain.join().unwrap();
    let error = match result {
        Ok(_) => panic!("full readiness channel must fail startup"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("ready channel is full"),
        "{error:#}"
    );
}
