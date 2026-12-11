use super::*;
use crate::{CommonGameState, GameState};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Notify, oneshot};

#[path = "shutdown_failure/startup_payload.rs"]
mod startup_payload;

#[path = "shutdown_failure/startup_cancellation.rs"]
mod startup_cancellation;

struct StopFailure {
    common: Arc<StdMutex<CommonGameState>>,
}

impl GameState for StopFailure {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.common.clone()
    }

    fn request_stop(&mut self) {
        panic!("injected game stop callback panic");
    }
}

#[tokio::test]
async fn stop_callback_panic_does_not_skip_other_games_or_official_drain() {
    let mut registry = super::super::GameRegistry::new();
    registry
        .register(ShutdownHandler(GameId::LANDLORD))
        .unwrap();
    registry
        .register(ShutdownHandler(GameId::DOMINOES))
        .unwrap();
    let failed = registry
        .slot_for_game_id(GameId::LANDLORD)
        .unwrap()
        .room_service
        .clone();
    let healthy = registry
        .slot_for_game_id(GameId::DOMINOES)
        .unwrap()
        .room_service
        .clone();
    let finishes = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let failed_common;
    let (release, pending) = oneshot::channel();
    let (settled, settlement) = oneshot::channel();
    {
        let mut room = failed.lock().await;
        add_room(&mut room, GameId::LANDLORD, "faulty");
        let common = room.room_common_state("faulty").unwrap();
        failed_common = common.clone();
        room.set_room_game_state("faulty", Box::new(StopFailure { common }));
        room.spawn_room_official_match("faulty", |_, _| async { Some((101, HashMap::new())) }, {
            let finishes = finishes.clone();
            move |_| async move {
                finishes.fetch_add(1, Ordering::SeqCst);
            }
        });
        assert!(
            room.room_official_match("faulty")
                .unwrap()
                .spawn_settlement({
                    let started = started.clone();
                    move |handle| async move {
                        assert_eq!(handle.wait().await.unwrap().id, 101);
                        started.notify_one();
                        pending.await.unwrap();
                        settled.send(()).unwrap();
                    }
                })
        );
    }
    let good_common = {
        let mut room = healthy.lock().await;
        add_room(&mut room, GameId::DOMINOES, "healthy");
        room.room_common_state("healthy").unwrap()
    };
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let mut task = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "shutdown-failure",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: std::time::Duration::from_secs(60),
            heartbeat_interval: std::time::Duration::from_secs(60),
        },
        registry,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
    })
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    stop.stop();
    let early = tokio::time::timeout(std::time::Duration::from_millis(100), &mut task).await;
    let returned_early = early.is_ok();
    release.send(()).unwrap();
    let result = match early {
        Ok(result) => result,
        Err(_) => tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
            .await
            .unwrap(),
    };
    assert!(
        result.is_ok(),
        "room callback panic must not unwind the service"
    );
    let error = result
        .unwrap()
        .err()
        .expect("the failed room stop must remain visible");
    assert!(error.to_string().contains("in 1 room(s)"), "{error:#}");
    assert!(
        !error.to_string().contains("faulty"),
        "shutdown errors must not expose room keys"
    );
    assert!(
        !returned_early,
        "shutdown must wait for the accepted settlement before reporting failure"
    );
    assert!(failed_common.lock().unwrap().stop_requested);
    assert!(
        good_common.lock().unwrap().stop_requested,
        "other game slots must still stop"
    );
    assert_eq!(finishes.load(Ordering::SeqCst), 1);
    settlement
        .await
        .expect("accepted settlement must be drained");
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
    assert_eq!(stats.client_count().await, 0);
}

#[tokio::test]
async fn official_task_failures_before_and_during_shutdown_are_reported_after_drain() {
    use std::time::Duration;

    let mut registry = super::super::GameRegistry::new();
    registry
        .register(ShutdownHandler(GameId::LANDLORD))
        .unwrap();
    registry
        .register(ShutdownHandler(GameId::DOMINOES))
        .unwrap();
    let handles = [GameId::LANDLORD, GameId::DOMINOES].map(|game| {
        registry
            .slot_for_game_id(game)
            .unwrap()
            .room_service
            .clone()
    });
    let first = {
        let mut room = handles[0].lock().await;
        add_room(&mut room, GameId::LANDLORD, "first");
        room.set_room_official_match("first", 101, HashMap::new());
        room.room_official_match("first").unwrap()
    };
    let (panic_started, panicking) = oneshot::channel();
    assert!(first.spawn_settlement::<_, ()>(move |_| async move {
        panic_started.send(()).unwrap();
        panic!("early settlement failure");
    }));
    // On this single-threaded runtime the failed worker has returned before
    // this test resumes, so accepting another task reaps that failure.
    panicking.await.unwrap();
    let (release, pending) = oneshot::channel();
    let (settled, settlement) = oneshot::channel();
    assert!(first.spawn_settlement(move |_| async move {
        pending.await.unwrap();
        settled.send(()).unwrap();
    }));
    let (finalizer_started, finalizing) = oneshot::channel();
    {
        let mut room = handles[1].lock().await;
        add_room(&mut room, GameId::DOMINOES, "second");
        room.spawn_room_official_match::<_, _, _, ()>(
            "second",
            |_, _| async { Some((102, HashMap::new())) },
            move |_| async move {
                finalizer_started.send(()).unwrap();
                panic!("finalization failure during shutdown");
            },
        );
    }

    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let mut task = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "official-task-failure",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        registry,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), finalizing)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !task.is_finished(),
        "unrelated accepted work is still pending"
    );
    release.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), &mut task)
        .await
        .unwrap()
        .unwrap();
    let error = result
        .err()
        .expect("stopping with two failed official tasks must fail");
    assert!(
        error
            .to_string()
            .contains("2 official background task(s) failed"),
        "{error:#}"
    );
    settlement.await.unwrap();
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}

#[tokio::test]
async fn startup_failure_drains_official_work_before_returning_the_cause() {
    for (context_panics, expected) in [
        (false, "websocket ready receiver is disconnected"),
        (true, "game context initialization panicked"),
    ] {
        let mut registry = super::super::GameRegistry::new();
        registry
            .register(ShutdownHandler(GameId::LANDLORD))
            .unwrap();
        if context_panics {
            registry.register(ContextPanicsHandler).unwrap();
        }
        let room = registry
            .slot_for_game_id(GameId::LANDLORD)
            .unwrap()
            .room_service
            .clone();
        let (settlement_started, started) = oneshot::channel();
        let (release, pending) = oneshot::channel();
        let (finalized, finished) = oneshot::channel();
        let common = {
            let mut room = room.lock().await;
            add_room(&mut room, GameId::LANDLORD, "starting");
            room.spawn_room_official_match(
                "starting",
                |_, _| async { Some((102, HashMap::new())) },
                move |id| async move {
                    let _ = finalized.send(id);
                },
            );
            let handle = room.room_official_match("starting").unwrap();
            assert!(handle.spawn_settlement(move |handle| async move {
                assert_eq!(handle.wait().await.unwrap().id, 102);
                settlement_started.send(()).unwrap();
                pending.await.unwrap();
            }));
            let common = room.room_common_state("starting").unwrap();
            if context_panics {
                room.set_room_game_state(
                    "starting",
                    Box::new(StopFailure {
                        common: common.clone(),
                    }),
                );
            }
            common
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (_stop, signal) = runtime_stop_channel();
        let (ready, listening) = std::sync::mpsc::sync_channel(1);
        let listening = if context_panics {
            Some(listening)
        } else {
            drop(listening);
            None
        };
        let mut task = tokio::spawn(super::super::run_game_registry_runtime_until_stopped_inner(
            RuntimeConfig {
                service_name: "startup-failure",
                listen_addr: address.to_string(),
                idle_timeout: std::time::Duration::from_secs(60),
                heartbeat_interval: std::time::Duration::from_secs(60),
            },
            registry,
            signal,
            Some(ready),
            Some(listener),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !common.lock().unwrap().stop_requested {
                assert!(
                    !task.is_finished(),
                    "startup returned without stopping the room"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("startup failure must stop the room");
        assert!(
            !task.is_finished(),
            "startup must wait for the pending settlement"
        );
        let _rebound = TcpListener::bind(address)
            .await
            .expect("startup failure must release the listening port before draining");
        release.send(()).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
            .await
            .unwrap()
            .unwrap();
        let error = result.err().expect("startup failure must be returned");
        let message = format!("{error:#}");
        assert!(message.contains(expected), "{message}");
        if context_panics {
            assert!(
                message.contains("websocket startup cleanup also failed"),
                "{message}"
            );
            assert!(
                message.contains("game stop callback panicked in 1 room(s)"),
                "{message}"
            );
        }
        assert_eq!(finished.await.unwrap(), 102);
        if let Some(listening) = listening {
            assert!(matches!(
                listening.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            ));
        }
    }
}

fn add_room(room: &mut RoomService, game: GameId, key: &str) {
    room.handle_common_request(1, &ClientRequest {
        route: share_type_public::Routes::JOIN as i32,
        data: serde_json::json!({
            "name": "owner", "password": key, "game_id": game as i32, "session_id": "test-session",
        }),
    }, game, || (GameSettings::new(1, 4), HashMap::new())).unwrap();
    assert!(room.room_exists(key));
}

struct ShutdownHandler(GameId);
impl GameHandler for ShutdownHandler {
    fn game_id(&self) -> GameId {
        self.0
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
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

struct ContextPanicsHandler;
impl GameHandler for ContextPanicsHandler {
    fn game_id(&self) -> GameId {
        GameId::DOMINOES
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        ShutdownHandler(GameId::DOMINOES).build_game_state()
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        ShutdownHandler(GameId::DOMINOES).build_room_settings()
    }
    fn set_context(&mut self, _: super::super::SessionSenders, _: Arc<Mutex<RoomService>>) {
        panic!("injected startup context failure");
    }
    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        panic!("failed startup must not process requests");
    }
}
