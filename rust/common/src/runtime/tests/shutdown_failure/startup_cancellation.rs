use super::*;
use crate::runtime::{GameRegistry, StopSignal};
use futures_util::FutureExt;
use std::time::Duration;

struct ContextHandler {
    game: GameId,
    calls: Arc<AtomicUsize>,
    initialized: Option<oneshot::Sender<()>>,
    stop_during_context: Option<tokio::sync::watch::Sender<bool>>,
}

impl GameHandler for ContextHandler {
    fn game_id(&self) -> GameId {
        self.game
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn set_context(&mut self, _: crate::SessionSenders, _: Arc<Mutex<RoomService>>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(stop) = self.stop_during_context.take() {
            stop.send_replace(true);
        }
        if let Some(initialized) = self.initialized.take() {
            initialized.send(()).unwrap();
        }
    }
    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
}

#[derive(Clone, Copy)]
enum Cancel {
    Signal,
    ControllerDropped,
    HostAborted,
}

#[tokio::test]
async fn stop_or_closed_controller_cancels_startup_lock_wait_and_drains_existing_work() {
    for cancel in [Cancel::Signal, Cancel::ControllerDropped] {
        assert_locked_startup_cancelled(cancel, false).await;
    }
}

#[tokio::test]
async fn aborting_startup_owner_keeps_background_cleanup_running_without_the_handler_lock() {
    assert_locked_startup_cancelled(Cancel::HostAborted, false).await;
}

#[tokio::test]
async fn cancelled_startup_reports_cleanup_failure_only_after_draining_settlement() {
    for cancel in [Cancel::Signal, Cancel::ControllerDropped] {
        assert_locked_startup_cancelled(cancel, true).await;
    }
}

async fn assert_locked_startup_cancelled(cancel: Cancel, stop_panics: bool) {
    let mut registry = GameRegistry::new();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let locked_calls = Arc::new(AtomicUsize::new(0));
    let (initialized, initialization) = oneshot::channel();
    for (game, calls, initialized) in [
        (GameId::LANDLORD, first_calls.clone(), Some(initialized)),
        (GameId::DOMINOES, locked_calls.clone(), None),
    ] {
        registry
            .register(ContextHandler {
                game,
                calls,
                initialized,
                stop_during_context: None,
            })
            .unwrap();
    }
    let first = registry.first_slot().unwrap().room_service.clone();
    let locked = registry.slot_for_game_id(GameId::DOMINOES).unwrap();
    let guard = locked.handler.clone().lock_owned().await;
    let (release, pending) = oneshot::channel();
    let (settled, settlement) = oneshot::channel();
    let (finished, finalizer) = oneshot::channel();
    let common = {
        let mut room = first.lock().await;
        add_room(&mut room, GameId::LANDLORD, "startup-cancelled");
        room.spawn_room_official_match(
            "startup-cancelled",
            |_, _| async { Some((101, HashMap::new())) },
            move |id| async move {
                finished.send(id).unwrap();
            },
        );
        assert!(
            room.room_official_match("startup-cancelled")
                .unwrap()
                .spawn_settlement(move |_| async move {
                    pending.await.unwrap();
                    settled.send(()).unwrap();
                })
        );
        let common = room.room_common_state("startup-cancelled").unwrap();
        if stop_panics {
            room.set_room_game_state(
                "startup-cancelled",
                Box::new(StopFailure {
                    common: common.clone(),
                }),
            );
        }
        common
    };
    let uninitialized = {
        let mut room = locked.room_service.lock().await;
        add_room(&mut room, GameId::DOMINOES, "not-initialized");
        room.room_common_state("not-initialized").unwrap()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (controller, rx) = tokio::sync::watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let mut task = tokio::spawn(
        super::super::super::run_game_registry_runtime_until_stopped_inner(
            RuntimeConfig {
                service_name: "startup-cancelled",
                listen_addr: address.to_string(),
                idle_timeout: Duration::from_secs(60),
                heartbeat_interval: Duration::from_secs(60),
            },
            registry,
            StopSignal::new(rx),
            Some(ready),
            Some(listener),
        ),
    );
    tokio::time::timeout(Duration::from_secs(2), initialization)
        .await
        .unwrap()
        .unwrap();
    match cancel {
        Cancel::Signal => {
            controller.send_replace(true);
        }
        Cancel::ControllerDropped => {
            drop(controller);
        }
        Cancel::HostAborted => {
            task.abort();
            assert!(matches!((&mut task).await, Err(error) if error.is_cancelled()));
        }
    }
    let stopped_without_lock = tokio::time::timeout(Duration::from_secs(2), async {
        while !common.lock().unwrap().stop_requested {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    // 旧实现也释放锁及工作闸门，让测试以断言失败结束而非遗留永远等待的任务。
    if !stopped_without_lock {
        drop(guard);
        release.send(()).ok();
        if !matches!(cancel, Cancel::HostAborted) {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut task).await;
        }
        panic!("startup cancellation must not wait for the handler lock");
    }
    assert!(uninitialized.lock().unwrap().stop_requested);
    assert_eq!(first_calls.load(Ordering::SeqCst), 1);
    assert_eq!(locked_calls.load(Ordering::SeqCst), 0);
    let _rebound = TcpListener::bind(address)
        .await
        .expect("cancelled startup releases its port before drain");
    assert!(matches!(
        listening.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    if !matches!(cancel, Cancel::HostAborted) {
        assert!(!task.is_finished(), "accepted settlement is still pending");
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), settlement)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), finalizer)
            .await
            .unwrap()
            .unwrap(),
        101
    );
    if !matches!(cancel, Cancel::HostAborted) {
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        if stop_panics {
            let error = result
                .err()
                .expect("cancelled startup reports its cleanup failure");
            assert!(error.to_string().contains("in 1 room(s)"), "{error:#}");
            assert!(!error.to_string().contains("startup-cancelled"));
        } else {
            assert_eq!(result.unwrap().client_count().await, 0);
        }
    }
    drop(guard);
    assert_eq!(locked_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stop_inside_context_skips_later_handlers_and_readiness() {
    for stop_in_last in [false, true] {
        let (controller, rx) = tokio::sync::watch::channel(false);
        let mut stop_in_context = Some(controller.clone());
        let calls = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
        let mut registry = GameRegistry::new();
        for (index, game) in [GameId::LANDLORD, GameId::DOMINOES].into_iter().enumerate() {
            let should_stop = if stop_in_last { index == 1 } else { index == 0 };
            registry
                .register(ContextHandler {
                    game,
                    calls: calls[index].clone(),
                    initialized: None,
                    stop_during_context: if should_stop {
                        stop_in_context.take()
                    } else {
                        None
                    },
                })
                .unwrap();
        }
        let (ready, listening) = std::sync::mpsc::sync_channel(1);
        crate::run_multi_game_runtime_until_stopped_with_ready(
            RuntimeConfig {
                service_name: "context-requests-stop",
                listen_addr: "127.0.0.1:0".into(),
                idle_timeout: Duration::from_secs(60),
                heartbeat_interval: Duration::from_secs(60),
            },
            registry,
            StopSignal::new(rx),
            ready,
        )
        .await
        .unwrap();
        assert_eq!(calls[0].load(Ordering::SeqCst), 1);
        assert_eq!(calls[1].load(Ordering::SeqCst), usize::from(stop_in_last));
        assert!(matches!(
            listening.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_stop_skips_context_and_readiness_before_internal_task_can_race() {
    for closed in [false, true] {
        for _ in 0..8 {
            let (controller, rx) = tokio::sync::watch::channel(false);
            if closed {
                drop(controller);
            } else {
                controller.send_replace(true);
            }
            let calls = Arc::new(AtomicUsize::new(0));
            let (ready, listening) = std::sync::mpsc::sync_channel(1);
            let stats = crate::run_room_runtime_until_stopped_with_ready(
                RuntimeConfig {
                    service_name: "buffered-startup-stop",
                    listen_addr: "127.0.0.1:0".into(),
                    idle_timeout: Duration::from_secs(60),
                    heartbeat_interval: Duration::from_secs(60),
                },
                ContextHandler {
                    game: GameId::LANDLORD,
                    calls: calls.clone(),
                    initialized: None,
                    stop_during_context: None,
                },
                StopSignal::new(rx),
                ready,
            )
            .await
            .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(stats.client_count().await, 0);
            assert!(matches!(
                listening.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            ));
        }
    }
}

#[tokio::test]
async fn false_stop_update_does_not_cancel_context_lock_wait_or_readiness() {
    let mut registry = GameRegistry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    registry
        .register(ContextHandler {
            game: GameId::LANDLORD,
            calls: calls.clone(),
            initialized: None,
            stop_during_context: None,
        })
        .unwrap();
    let slot = registry.first_slot().unwrap();
    let guard = slot.handler.clone().lock_owned().await;
    let (controller, rx) = tokio::sync::watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "false-startup-stop",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        registry,
        StopSignal::new(rx),
        ready,
    );
    tokio::pin!(server);
    assert!((&mut server).now_or_never().is_none());
    controller.send_replace(false);
    assert!((&mut server).now_or_never().is_none());
    drop(guard);
    let stats = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                result = &mut server => { result.unwrap(); panic!("live startup must keep serving"); }
                _ = tokio::task::yield_now() => { if let Ok(stats) = listening.try_recv() { break stats; } }
            }
        }
    }).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    controller.send_replace(true);
    let stopped = tokio::time::timeout(Duration::from_secs(2), &mut server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.listen_addr(), stats.listen_addr());
}
