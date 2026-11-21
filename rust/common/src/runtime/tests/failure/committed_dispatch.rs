use super::*;
use share_type_public::{CommonEvent, GameParam, GameParamRange, Routes, WsCode};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Notify, oneshot};

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

struct FailingHook {
    armed: Arc<AtomicBool>,
    failed: Arc<Notify>,
    context: Option<oneshot::Sender<crate::SessionSenders>>,
}

impl GameHandler for FailingHook {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (
            GameSettings {
                values: HashMap::from([("rounds".to_owned(), 2)]),
                ..GameSettings::new(1, 4)
            },
            HashMap::from([(
                "rounds".to_owned(),
                GameParam::Range(GameParamRange {
                    default: 2,
                    min: 1,
                    max: 4,
                }),
            )]),
        )
    }
    fn set_context(&mut self, senders: crate::SessionSenders, _: Arc<Mutex<RoomService>>) {
        self.context.take().unwrap().send(senders).ok().unwrap();
    }
    fn after_common_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        _: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        if self.armed.swap(false, Ordering::SeqCst) {
            // 模拟先改写消息再失败，不能向其他玩家发送部分游戏扩展消息。
            dispatch.messages.clear();
            for recipient in room.connected_session_ids("shared") {
                dispatch.messages.push(Delivery {
                    recipient,
                    payload: OutboundPayload::Event(CommonEvent {
                        code: 5999,
                        data: serde_json::json!({"actor": session}),
                    }),
                });
            }
            self.failed.notify_one();
            panic!("injected post-commit hook failure");
        }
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

async fn next_json(client: &mut Client) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client
                .next()
                .await
                .expect("peer remains connected")
                .expect("valid frame")
            {
                return serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .expect("committed event must survive a failed game callback")
}

async fn join(client: &mut Client, name: &str, key: &str) {
    assert_eq!(
        request(
            client,
            Routes::JOIN as i32,
            serde_json::json!({"name":name, "password":key, "game_id":GameId::LANDLORD as i32})
        )
        .await["code"],
        WsResponseCode::JOINED as i32
    );
}

async fn assert_committed_dispatch(route: Routes, actor_is_owner: bool, check_ordering: bool) {
    let armed = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(Notify::new());
    let (context_tx, context_rx) = oneshot::channel();
    let mut registry = GameRegistry::new();
    registry
        .register(FailingHook {
            armed: armed.clone(),
            failed: failed.clone(),
            context: Some(context_tx),
        })
        .unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "committed-dispatch",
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
    let senders = context_rx.await.unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut owner, _) = connect_async(&url).await.unwrap();
    let (mut guest, _) = connect_async(&url).await.unwrap();
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    join(&mut owner, "owner", "shared").await;
    if route as i32 != Routes::JOIN as i32 {
        join(&mut guest, "guest", "shared").await;
        assert_eq!(next_json(&mut owner).await["code"], WsCode::JOIN as i32);
    }
    join(&mut healthy, "healthy", "healthy").await;
    assert_eq!(
        service.lock().await.room_configs("shared").unwrap()["rounds"],
        2
    );
    let (actor, peer) = if actor_is_owner {
        (&mut owner, &mut guest)
    } else {
        (&mut guest, &mut owner)
    };
    let data = if route as i32 == Routes::JOIN as i32 {
        serde_json::json!({"name":"guest", "password":"shared", "game_id":GameId::LANDLORD as i32})
    } else {
        serde_json::json!({"request_id":"committed-1", "current_configs":{"rounds":4}})
    };
    let sending = if check_ordering {
        Some(senders.lock().await)
    } else {
        None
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
    if check_ordering {
        tokio::time::timeout(Duration::from_secs(2), failed.notified())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(40), service.lock())
                .await
                .is_err(),
            "the committed dispatch must be queued before another request can acquire the room"
        );
    }
    drop(sending);
    let expected = if route as i32 == Routes::JOIN as i32 {
        WsCode::JOIN
    } else if route as i32 == Routes::SETTING as i32 {
        WsCode::SETTING
    } else if actor_is_owner {
        WsCode::DISBAND
    } else {
        WsCode::QUIT
    };
    let event = next_json(peer).await;
    assert_eq!(
        event["code"], expected as i32,
        "only committed common messages survive: {event}"
    );
    assert!(event.get("route").is_none());
    if route as i32 == Routes::JOIN as i32 {
        assert_eq!(
            event["data"]["is_active"], true,
            "JOIN must precede the disconnect event"
        );
    }
    if route as i32 == Routes::SETTING as i32 {
        assert_eq!(event["data"]["current_configs"]["rounds"], 4);
        assert_eq!(
            service.lock().await.room_configs("shared").unwrap()["rounds"],
            4
        );
    }
    if route as i32 == Routes::JOIN as i32 || route as i32 == Routes::SETTING as i32 {
        let disconnected = next_json(peer).await;
        assert_eq!(disconnected["code"], WsCode::JOIN as i32);
        assert_eq!(disconnected["data"]["is_active"], false);
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = actor.next().await {
            assert!(
                !matches!(frame, Message::Text(_)),
                "failed actor cannot receive a success response or partial hook event: {frame:?}"
            );
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await
    .expect("failed actor transport closes");
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed actor connection is cleaned up");
    assert!(!server.is_finished());
    assert_eq!(
        request(&mut healthy, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::NOT_IN_RANGE as i32
    );
    peer.send(Message::Text(
        serde_json::json!({"route":5902, "data":{}})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let response = next_json(peer).await;
    assert_eq!(
        response["route"], 5902,
        "no partial hook event can remain in the peer queue"
    );
    assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    if route as i32 == Routes::DISBAND as i32
        || (route as i32 == Routes::QUIT as i32 && actor_is_owner)
    {
        assert!(!service.lock().await.room_exists("shared"));
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}

#[tokio::test]
async fn disband_hook_panic_does_not_lose_the_committed_disband_event() {
    assert_committed_dispatch(Routes::DISBAND, true, false).await;
}
#[tokio::test]
async fn owner_quit_hook_panic_does_not_lose_the_committed_disband_event() {
    assert_committed_dispatch(Routes::QUIT, true, false).await;
}
#[tokio::test]
async fn guest_quit_hook_panic_does_not_lose_the_committed_quit_event() {
    assert_committed_dispatch(Routes::QUIT, false, false).await;
}
#[tokio::test]
async fn join_hook_panic_preserves_join_before_disconnect_notifications() {
    assert_committed_dispatch(Routes::JOIN, false, false).await;
}
#[tokio::test]
async fn setting_hook_panic_preserves_the_committed_setting_event() {
    assert_committed_dispatch(Routes::SETTING, true, false).await;
}

#[tokio::test]
async fn failed_hook_keeps_room_locked_until_committed_dispatch_is_queued() {
    assert_committed_dispatch(Routes::JOIN, false, true).await;
}
