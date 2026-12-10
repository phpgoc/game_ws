use super::*;
use futures_util::FutureExt;
use std::{
    panic::AssertUnwindSafe,
    sync::{Weak, atomic::AtomicBool},
    time::Duration,
};

type HandlerLock = Mutex<Box<dyn GameHandler>>;

struct NestedPayload(Arc<AtomicUsize>);

impl Drop for NestedPayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(Self(self.0.clone()));
    }
}

struct StartupPayload {
    handler: Weak<HandlerLock>,
    unlocked: Arc<AtomicBool>,
    dropped: Arc<AtomicUsize>,
    nested: Arc<AtomicUsize>,
    recursive: bool,
}

impl Drop for StartupPayload {
    fn drop(&mut self) {
        let handler = self.handler.upgrade().unwrap();
        self.unlocked
            .store(handler.try_lock().is_ok(), Ordering::SeqCst);
        self.dropped.fetch_add(1, Ordering::SeqCst);
        if self.recursive {
            std::panic::panic_any(NestedPayload(self.nested.clone()));
        }
    }
}

struct Handler {
    payload: Option<StartupPayload>,
    calls: Arc<AtomicUsize>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::DOMINOES
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn set_context(&mut self, _: crate::SessionSenders, room: Arc<Mutex<RoomService>>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // 初始化可能先产生副作用，再失败；这些房间也必须停止。
        let mut room = room.try_lock().unwrap();
        add_room(&mut room, GameId::DOMINOES, "partially-initialized");
        drop(room);
        std::panic::panic_any(self.payload.take().unwrap());
    }
    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        panic!("failed initialization cannot serve game requests");
    }
}

struct Probe {
    unlocked: Arc<AtomicBool>,
    dropped: Arc<AtomicUsize>,
    nested: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}

fn register_failing_handler(
    registry: &mut super::super::super::GameRegistry,
    recursive: bool,
) -> Probe {
    let probe = Probe {
        unlocked: Arc::default(),
        dropped: Arc::default(),
        nested: Arc::default(),
        calls: Arc::default(),
    };
    registry
        .register(Handler {
            payload: None,
            calls: probe.calls.clone(),
        })
        .unwrap();
    let slot = registry.slot_for_game_id(GameId::DOMINOES).unwrap();
    // 注册后才能构造弱引用；测试保持 trait object，不改变生产接口。
    let replacement = Handler {
        payload: Some(StartupPayload {
            handler: Arc::downgrade(&slot.handler),
            unlocked: probe.unlocked.clone(),
            dropped: probe.dropped.clone(),
            nested: probe.nested.clone(),
            recursive,
        }),
        calls: probe.calls.clone(),
    };
    *slot.handler.try_lock().unwrap() = Box::new(replacement);
    probe
}

fn contained<T>(result: std::thread::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(payload) => {
            // 使旧版本的失败保持为测试失败，避免递归析构终止测试进程。
            std::mem::forget(payload);
            None
        }
    }
}

#[tokio::test]
async fn context_payload_is_disposed_outside_the_handler_lock_without_escaping() {
    for recursive in [false, true] {
        let mut registry = super::super::super::GameRegistry::new();
        let probe = register_failing_handler(&mut registry, recursive);
        let (_stop, mut signal) = runtime_stop_channel();
        let mut startup_stop = signal.clone();
        let result = contained(
            AssertUnwindSafe(registry.set_context(
                Arc::new(Mutex::new(HashMap::new())),
                &mut signal,
                &mut startup_stop,
            ))
            .catch_unwind()
            .await,
        )
        .expect("initialization must return an error rather than unwind");
        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            "game context initialization panicked in slot 0"
        );
        assert!(
            probe.unlocked.load(Ordering::SeqCst),
            "payload destructor cannot run under the handler lock"
        );
        assert_eq!(probe.dropped.load(Ordering::SeqCst), 1);
        assert_eq!(probe.nested.load(Ordering::SeqCst), 0);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        let slot = registry.first_slot().unwrap();
        let (tasks, failures) = slot.room_service.lock().await.close_runtime_tasks();
        assert_eq!(failures, 0);
        assert_eq!(crate::official::drain_official_tasks(tasks).await, 0);
    }
}

#[tokio::test]
async fn recursive_startup_payload_still_stops_rooms_releases_port_and_drains_accepted_work() {
    let mut registry = super::super::super::GameRegistry::new();
    registry
        .register(ShutdownHandler(GameId::LANDLORD))
        .unwrap();
    let probe = register_failing_handler(&mut registry, true);
    let healthy_room = registry
        .slot_for_game_id(GameId::LANDLORD)
        .unwrap()
        .room_service
        .clone();
    let failed_room = registry
        .slot_for_game_id(GameId::DOMINOES)
        .unwrap()
        .room_service
        .clone();
    let (release, pending) = oneshot::channel();
    let (settled, settlement) = oneshot::channel();
    let (finished, finalizer) = oneshot::channel();
    let healthy = {
        let mut room = healthy_room.lock().await;
        add_room(&mut room, GameId::LANDLORD, "already-initialized");
        room.spawn_room_official_match(
            "already-initialized",
            |_, _| async { Some((101, HashMap::new())) },
            move |id| async move {
                finished.send(id).unwrap();
            },
        );
        assert!(
            room.room_official_match("already-initialized")
                .unwrap()
                .spawn_settlement(move |_| async move {
                    pending.await.unwrap();
                    settled.send(()).unwrap();
                })
        );
        room.room_common_state("already-initialized").unwrap()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_stop, signal) = runtime_stop_channel();
    let startup_stop = signal.clone();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    // 直接运行内部 Future，旧实现的 panic 可由测试捕获而不会析构递归载荷。
    let mut server = tokio::spawn(async move {
        contained(
            AssertUnwindSafe(super::super::super::server::run_game_registry_runtime(
                RuntimeConfig {
                    service_name: "startup-payload",
                    listen_addr: address.to_string(),
                    idle_timeout: Duration::from_secs(60),
                    heartbeat_interval: Duration::from_secs(60),
                },
                registry,
                signal,
                startup_stop,
                Some(ready),
                Some(listener),
            ))
            .catch_unwind()
            .await,
        )
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !healthy.lock().unwrap().stop_requested && !server.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        healthy.lock().unwrap().stop_requested,
        "failed startup must stop earlier game slots"
    );
    let partial = failed_room
        .lock()
        .await
        .room_common_state("partially-initialized")
        .unwrap();
    assert!(partial.lock().unwrap().stop_requested);
    assert!(probe.unlocked.load(Ordering::SeqCst));
    assert_eq!(probe.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(probe.nested.load(Ordering::SeqCst), 0);
    assert!(
        !server.is_finished(),
        "startup must wait for accepted settlement"
    );
    let _rebound = TcpListener::bind(address)
        .await
        .expect("failed startup releases the port before draining");
    assert!(matches!(
        listening.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
    release.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), &mut server)
        .await
        .unwrap()
        .unwrap()
        .expect("startup failure must be returned without unwinding")
        .err()
        .expect("initialization still fails");
    assert_eq!(
        error.to_string(),
        "game context initialization panicked in slot 1"
    );
    settlement.await.unwrap();
    assert_eq!(finalizer.await.unwrap(), 101);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}
