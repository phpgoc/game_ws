use super::*;
use crate::SessionSenders;
use std::time::Duration;
use tokio::sync::oneshot;

struct OfficialTaskHandler(Option<oneshot::Sender<Arc<Mutex<RoomService>>>>);

impl GameHandler for OfficialTaskHandler {
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
    fn set_context(&mut self, _: SessionSenders, room: Arc<Mutex<RoomService>>) {
        self.0.take().unwrap().send(room).ok().unwrap();
    }
}

#[tokio::test]
async fn stop_waits_for_pending_official_creation_and_its_finalizer() {
    assert_official_drain(false, Cancellation::None).await;
}

#[tokio::test]
async fn stop_waits_for_settlement_after_its_room_state_is_cleared() {
    assert_official_drain(true, Cancellation::None).await;
}

#[tokio::test]
async fn cancelling_runtime_preserves_pending_creation_finalization_and_settlement() {
    assert_official_drain(false, Cancellation::BeforeStop).await;
}

#[tokio::test]
async fn cancelling_during_drain_preserves_settlement_after_room_state_is_cleared() {
    assert_official_drain(true, Cancellation::DuringDrain).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cancellation {
    None,
    BeforeStop,
    DuringDrain,
}

async fn assert_official_drain(clear_room: bool, cancellation: Cancellation) {
    let (context, room) = oneshot::channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let (stop, signal) = runtime_stop_channel();
    let mut runtime = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "official-drain-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(30),
        },
        OfficialTaskHandler(Some(context)),
        signal,
        ready,
    ));
    let room = room.await.unwrap();
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let (created, create) = oneshot::channel();
    let (finished, finish) = oneshot::channel();
    let (finishing, mut started) = oneshot::channel();
    let (settled, settlement) = oneshot::channel();
    let (settling, settlement_started) = oneshot::channel();
    {
        let mut service = room.lock().await;
        service.handle_common_request(1, &ClientRequest {
            route: share_type_public::Routes::JOIN as i32,
            data: serde_json::json!({"name": "owner", "password": "draining", "game_id": GameId::LANDLORD as i32, "session_id": "test-session"}),
        }, GameId::LANDLORD, || (GameSettings::new(1,4), HashMap::new())).unwrap();
        service.spawn_room_official_match(
            "draining",
            |_, _| async move {
                create.await.unwrap();
                Some((101, HashMap::new()))
            },
            move |id| async move {
                assert_eq!(id, 101);
                finishing.send(()).unwrap();
                finish.await.unwrap();
            },
        );
        let handle = service.room_official_match("draining").unwrap();
        assert!(handle.spawn_settlement(|handle| async move {
            assert_eq!(handle.wait().await.unwrap().id, 101);
            settling.send(()).unwrap();
            settlement.await.unwrap();
        }));
        if clear_room {
            service.clear_room_game_state("draining");
            service.set_room_official_match("draining", 202, HashMap::new());
        }
    }
    if cancellation == Cancellation::BeforeStop {
        runtime.abort();
        assert!(matches!((&mut runtime).await, Err(error) if error.is_cancelled()));
    } else {
        stop.stop();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut runtime)
                .await
                .is_err(),
            "normal stop must wait for pending official creation"
        );
    }
    created.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), &mut started)
        .await
        .expect("stop must signal finalization while room handles still exist")
        .unwrap();
    // finalizer 已开始，监听器必须先释放。立即重绑并持有地址，避免排空后
    // 再探测拒连时被其他并行测试复用临时端口，造成误判或连入无关服务。
    let replacement = TcpListener::bind(stats.listen_addr())
        .await
        .expect("stop releases the original listener before official tasks finish draining");
    if cancellation == Cancellation::DuringDrain {
        runtime.abort();
        assert!(matches!((&mut runtime).await, Err(error) if error.is_cancelled()));
    } else if cancellation == Cancellation::None {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut runtime)
                .await
                .is_err(),
            "normal stop must wait for the finalizer"
        );
    }
    assert_eq!(stats.room_count().await, 1);
    finished.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), settlement_started)
        .await
        .unwrap()
        .unwrap();
    if cancellation == Cancellation::None {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut runtime)
                .await
                .is_err(),
            "finalization must not skip an in-flight settlement"
        );
    }
    settled.send(()).unwrap();
    if cancellation == Cancellation::None {
        tokio::time::timeout(Duration::from_secs(2), runtime)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&room) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runtime releases its registry and private stats after draining");
    assert_eq!(replacement.local_addr().unwrap(), stats.listen_addr());
}
