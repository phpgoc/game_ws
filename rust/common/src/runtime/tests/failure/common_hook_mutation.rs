use super::*;
use share_type_public::{CommonEvent, GameParam, GameParamRange, Routes, WsCode};
use std::sync::atomic::{AtomicBool, Ordering};

const ROOM: &str = "hook-room";
type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

struct PartialHook {
    armed: Arc<AtomicBool>,
    poison: bool,
}

impl GameHandler for PartialHook {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (
            GameSettings {
                values: HashMap::from([("rounds".into(), 2)]),
                ..GameSettings::new(1, 4)
            },
            HashMap::from([(
                "rounds".into(),
                GameParam::Range(GameParamRange {
                    default: 2,
                    min: 1,
                    max: 4,
                }),
            )]),
        )
    }
    fn after_common_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        _: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        // 游戏扩展可能同时改写状态和消息；失败后都不能继续被使用。
        dispatch.messages.clear();
        for recipient in room.connected_session_ids(ROOM) {
            dispatch.messages.push(Delivery {
                recipient,
                payload: OutboundPayload::Event(CommonEvent {
                    code: 5999,
                    data: serde_json::json!({"actor": session}),
                }),
            });
        }
        let common = room.room_common_state(ROOM).unwrap();
        let mut common = common.lock().unwrap();
        common.set_avatar(0, "partial-hook-mutation");
        if self.poison {
            panic!("injected hook failure while holding the modified common state");
        }
        drop(common);
        panic!("injected hook failure after releasing the modified common state");
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE)
    }
}

#[derive(Clone, Copy, Debug)]
enum Case {
    Join,
    Setting,
    GuestQuit,
    RejectedBack,
}

async fn next_json(client: &mut Client) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .expect("expected committed event or retirement notice")
}

async fn join(client: &mut Client, name: &str, key: &str) -> Value {
    request(
        client,
        Routes::JOIN as i32,
        serde_json::json!({
            "name": name, "password": key, "game_id": GameId::LANDLORD as i32,
        }),
    )
    .await
}

async fn assert_hook_retirement(case: Case, poison: bool) {
    let armed = Arc::new(AtomicBool::new(false));
    let mut registry = GameRegistry::new();
    registry
        .register(PartialHook {
            armed: armed.clone(),
            poison,
        })
        .unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "partial-common-hook",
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
    let mut owner = connect_async(&url).await.unwrap().0;
    let mut guest = connect_async(&url).await.unwrap().0;
    let mut healthy = connect_async(&url).await.unwrap().0;
    assert_eq!(
        join(&mut owner, "owner", ROOM).await["code"],
        WsResponseCode::JOINED as i32
    );
    if !matches!(case, Case::Join) {
        assert_eq!(
            join(&mut guest, "guest", ROOM).await["code"],
            WsResponseCode::JOINED as i32
        );
        assert_eq!(next_json(&mut owner).await["code"], WsCode::JOIN as i32);
    }
    assert_eq!(
        join(&mut healthy, "healthy", "healthy-room").await["code"],
        WsResponseCode::JOINED as i32
    );
    let failed_common = service.lock().await.room_common_state(ROOM).unwrap();
    let healthy_common = service
        .lock()
        .await
        .room_common_state("healthy-room")
        .unwrap();
    let identity = service.lock().await.room_identity(ROOM).unwrap();
    let (actor, peer) = if matches!(case, Case::Join | Case::GuestQuit) {
        (&mut guest, &mut owner)
    } else {
        (&mut owner, &mut guest)
    };
    let (route, data, committed) = match case {
        Case::Join => (
            Routes::JOIN,
            serde_json::json!({
                "name":"guest", "password":ROOM, "game_id":GameId::LANDLORD as i32,
            }),
            Some(WsCode::JOIN),
        ),
        Case::Setting => (
            Routes::SETTING,
            serde_json::json!({"current_configs":{"rounds":4}}),
            Some(WsCode::SETTING),
        ),
        Case::GuestQuit => (Routes::QUIT, serde_json::json!({}), Some(WsCode::QUIT)),
        Case::RejectedBack => (Routes::BACK, serde_json::json!({}), None),
    };
    armed.store(true, Ordering::SeqCst);
    actor
        .send(Message::Text(
            serde_json::json!({"route":route as i32, "data":data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = actor.next().await {
            assert!(
                !matches!(frame, Message::Text(_)),
                "failed actor received success or a partial event: {frame:?}"
            );
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed actor must disconnect");
    assert!(
        !service.lock().await.room_exists(ROOM),
        "{case:?}: post-commit hook failure retained a partially modified room"
    );
    assert_eq!(failed_common.is_poisoned(), poison);
    assert!(
        failed_common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop_requested
    );
    assert!(!healthy_common.lock().unwrap().stop_requested);
    if let Some(code) = committed {
        let event = next_json(peer).await;
        assert_eq!(event["code"], code as i32);
        assert!(event.get("route").is_none());
        if matches!(case, Case::Join) {
            assert_eq!(event["data"]["is_active"], true);
        }
        if matches!(case, Case::Setting) {
            assert_eq!(event["data"]["current_configs"]["rounds"], 4);
        }
    }
    let disband = next_json(peer).await;
    assert!(disband.get("route").is_none());
    assert_eq!(
        disband["code"],
        WsCode::DISBAND as i32,
        "no partial event or disconnect notification may precede retirement"
    );
    assert!(service.lock().await.connected_session_ids(ROOM).is_empty());
    for client in [peer, &mut healthy] {
        client
            .send(Message::Text(
                serde_json::json!({"route":5902, "data":{}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let response = next_json(client).await;
        assert_eq!(
            response["route"], 5902,
            "no partial or late game event may remain in the queue"
        );
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    }
    let mut recreated = connect_async(&url).await.unwrap().0;
    let joined = join(&mut recreated, "new-owner", ROOM).await;
    assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
    assert_eq!(joined["data"]["self_position"], 0);
    assert_eq!(joined["data"]["existing_members"], serde_json::json!([]));
    let service_guard = service.lock().await;
    assert_ne!(service_guard.room_identity(ROOM), Some(identity));
    let fresh = service_guard.room_common_state(ROOM).unwrap();
    assert!(!Arc::ptr_eq(&fresh, &failed_common));
    assert_eq!(service_guard.room_configs(ROOM).unwrap()["rounds"], 2);
    drop(service_guard);
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}

#[tokio::test]
async fn post_commit_hook_failure_after_unlock_retires_partial_state() {
    for case in [
        Case::Join,
        Case::Setting,
        Case::GuestQuit,
        Case::RejectedBack,
    ] {
        assert_hook_retirement(case, false).await;
    }
}

#[tokio::test]
async fn post_commit_hook_failure_with_poison_preserves_committed_events_before_retirement() {
    for case in [
        Case::Join,
        Case::Setting,
        Case::GuestQuit,
        Case::RejectedBack,
    ] {
        assert_hook_retirement(case, true).await;
    }
}
