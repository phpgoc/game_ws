use super::*;
use crate::{CommonGameState, GameState};
use std::sync::Mutex as StdMutex;
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
enum Failure {
    Mark,
    OwnerStatus,
    PoisonedRequest,
}

struct BrokenDisconnect {
    common: Arc<StdMutex<CommonGameState>>,
    failure: Failure,
}

impl GameState for BrokenDisconnect {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.common.clone()
    }
    fn mark_disconnected(&mut self, position: usize) {
        let mut common = self.common.lock().unwrap();
        common.mark_disconnected(position);
        assert!(
            !matches!(self.failure, Failure::Mark),
            "disconnect callback failed"
        );
    }
    fn is_disconnected(&self, position: usize) -> bool {
        assert!(
            !matches!(self.failure, Failure::OwnerStatus),
            "cleanup admission failed"
        );
        self.common.lock().unwrap().is_disconnected(position)
    }
}

struct Handler;

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        if request.route == 5901 {
            let key = room.room_key_of(session).unwrap();
            let common = room.room_common_state(&key).unwrap();
            let mut common = common.lock().unwrap();
            common.paused = true;
            panic!("game request poisoned the shared state");
        }
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

#[tokio::test]
async fn close_callback_failure_retires_room_and_keeps_peer_socket_usable() {
    assert_disconnect_failure(Failure::Mark).await;
}

#[tokio::test]
async fn cleanup_admission_failure_does_not_send_partial_inactive_event() {
    assert_disconnect_failure(Failure::OwnerStatus).await;
}

#[tokio::test]
async fn poisoned_game_request_does_not_leave_room_or_block_official_finalization() {
    assert_disconnect_failure(Failure::PoisonedRequest).await;
}

async fn assert_disconnect_failure(failure: Failure) {
    let mut registry = GameRegistry::new();
    registry.register(Handler).unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "disconnect-failure",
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
    let url = format!("ws://{}", stats.listen_addr());
    let (mut owner, _) = connect_async(&url).await.unwrap();
    let (mut guest, _) = connect_async(&url).await.unwrap();
    let (mut other, _) = connect_async(&url).await.unwrap();
    for (client, name, key) in [
        (&mut owner, "owner", "faulty"),
        (&mut guest, "guest", "faulty"),
        (&mut other, "other", "healthy"),
    ] {
        assert_eq!(request(client, share_type_public::Routes::JOIN as i32, serde_json::json!({ "name": name, "password": key, "game_id": GameId::LANDLORD as i32, "session_id": format!("fixture-{name}") })).await["code"], WsResponseCode::JOINED as i32);
    }
    let (create, creation) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let (settle, settled) = oneshot::channel();
    let common = {
        let mut room = service.lock().await;
        room.spawn_room_official_match(
            "faulty",
            |_, _| async move {
                creation.await.unwrap();
                Some((101, HashMap::new()))
            },
            move |id| async move {
                finish.send(id).unwrap();
            },
        );
        let handle = room.room_official_match("faulty").unwrap();
        assert!(handle.spawn_settlement(move |handle| async move {
            settle.send(handle.wait().await.unwrap().id).unwrap();
        }));
        let common = room.room_common_state("faulty").unwrap();
        common.lock().unwrap().turn_countdown = 30;
        room.set_room_game_state(
            "faulty",
            Box::new(BrokenDisconnect {
                common: common.clone(),
                failure,
            }),
        );
        common
    };
    if matches!(failure, Failure::PoisonedRequest) {
        owner
            .send(Message::Text(
                serde_json::json!({ "route": 5901, "data": {} })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    } else {
        owner.close(None).await.unwrap();
    }
    let event = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = guest.next().await.unwrap().unwrap() {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event.get("route").is_none() {
                    break event;
                }
            }
        }
    })
    .await
    .expect("peer must receive DISBAND after failed disconnect");
    assert_eq!(
        event["code"],
        share_type_public::WsCode::DISBAND as i32,
        "never publish the partially built inactive event"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if stats.client_count().await == 2 && !service.lock().await.room_exists("faulty") {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        common.is_poisoned(),
        !matches!(failure, Failure::OwnerStatus)
    );
    {
        let state = common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(state.stop_requested);
        assert!(!state.paused);
        assert_eq!(state.turn_countdown, 0);
    }
    assert_eq!(request(&mut guest, share_type_public::Routes::JOIN as i32, serde_json::json!({ "name": "guest", "password": "faulty", "game_id": GameId::LANDLORD as i32 })).await["code"], WsResponseCode::JOINED as i32);
    assert_eq!(
        request(&mut other, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    create.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), finished)
            .await
            .unwrap()
            .unwrap(),
        101
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), settled)
            .await
            .unwrap()
            .unwrap(),
        101
    );
    assert_eq!(
        request(&mut guest, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}
