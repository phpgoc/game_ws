use super::*;
use tokio::sync::Notify;

struct CreationHandler(Arc<Notify>);

impl GameHandler for CreationHandler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn after_common_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: &ClientRequest,
        _: &mut Dispatch,
    ) {
        if request.route == share_type_public::Routes::JOIN as i32 {
            let key = room.room_key_of(session).unwrap();
            room.spawn_room_official_match(
                &key,
                {
                    let entered = self.0.clone();
                    move |_, key| -> std::future::Ready<Option<(i32, HashMap<usize, i32>)>> {
                        if key == "panic-room" {
                            entered.notify_one();
                            panic!("injected creation constructor panic in websocket JOIN");
                        }
                        std::future::ready(Some((202, HashMap::new())))
                    }
                },
                |_| async {},
            );
        }
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

#[tokio::test]
async fn creation_constructor_panic_keeps_joined_websocket_and_other_rooms_usable() {
    let entered = Arc::new(Notify::new());
    let mut registry = GameRegistry::new();
    registry.register(CreationHandler(entered.clone())).unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "creation-panic",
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
    let (mut client, _) = connect_async(&url).await.unwrap();
    let response = request(&mut client, share_type_public::Routes::JOIN as i32, serde_json::json!({
        "name": "owner", "password": "panic-room", "game_id": GameId::LANDLORD as i32, "session_id": "fixture",
    })).await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    let handle = service
        .lock()
        .await
        .room_official_match("panic-room")
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), handle.wait())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        request(&mut client, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    assert_eq!(stats.client_count().await, 1);
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    let response = request(&mut healthy, share_type_public::Routes::JOIN as i32, serde_json::json!({
        "name": "other", "password": "healthy-room", "game_id": GameId::LANDLORD as i32, "session_id": "other-fixture",
    })).await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    let handle = service
        .lock()
        .await
        .room_official_match("healthy-room")
        .unwrap();
    assert_eq!(handle.wait().await.unwrap().id, 202);
    stop.stop();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    let error = result
        .err()
        .expect("shutdown must report failed match creation");
    assert!(
        error
            .to_string()
            .contains("1 official background task(s) failed"),
        "{error:#}"
    );
    assert_eq!(stats.client_count().await, 0);
}
