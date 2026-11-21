use super::*;
use crate::{CommonGameState, GameState};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Notify, oneshot};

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
    assert!(error.to_string().contains("faulty"), "{error:#}");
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
