use super::*;
use crate::CommonGameState;
use share_type_public::{Routes, WsCode};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;
type Common = Arc<StdMutex<CommonGameState>>;
const FAIL_ROUTE: i32 = 5910;

struct PartialMutationHandler {
    start: bool,
    poison: bool,
    builds: Arc<AtomicUsize>,
    produced: tokio::sync::mpsc::UnboundedSender<Common>,
}

impl GameHandler for PartialMutationHandler {
    fn authorize_join(
        &self,
        join: &share_type_public::WsJoinRequest,
    ) -> crate::JoinAuthorizationFuture {
        let user_id = if self.start {
            Some(match join.name.as_str() {
                "owner" => 1,
                "guest" => 2,
                _ => 3,
            })
        } else {
            None
        };
        Box::pin(async move {
            crate::JoinAuthorization {
                user_id,
                has_active_membership: true,
                ..crate::JoinAuthorization::ALLOW_NONMEMBER
            }
        })
    }
    fn requires_start_membership_refresh(&self) -> bool {
        self.start
    }
    fn refresh_start_membership(
        &self,
        identity: crate::OfficialStartIdentity,
    ) -> crate::StartAuthorizationFuture {
        Box::pin(async move {
            crate::JoinAuthorization {
                user_id: Some(identity.user_id),
                has_active_membership: true,
                ..crate::JoinAuthorization::ALLOW_NONMEMBER
            }
        })
    }
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        let common = Arc::new(StdMutex::new(CommonGameState::default()));
        self.produced.send(common.clone()).unwrap();
        Box::new(SharedGameState::from_common(common))
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        if request.route == FAIL_ROUTE || (self.start && request.route == Routes::START as i32) {
            let key = room.room_key_of(session).unwrap();
            let common = room.room_common_state(&key).unwrap();
            let mut state = common.lock().unwrap();
            state.set_avatar(0, "partially-mutated-avatar");
            if self.poison {
                panic!("injected game failure while holding common lock");
            }
            drop(state);
            panic!("injected game failure after releasing common lock");
        }
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

async fn join(client: &mut Client, key: &str, name: &str) -> Value {
    request(
        client,
        Routes::JOIN as i32,
        serde_json::json!({
            "game_id": GameId::LANDLORD as i32, "password":key, "name":name, "session_id":format!("fixture-{name}"),
        }),
    )
    .await
}

#[tokio::test]
async fn game_request_failure_without_poison_retires_partial_state_and_notifies_peers() {
    assert_partial_game_failure(false, false).await;
}

#[tokio::test]
async fn game_request_failure_with_poison_retires_partial_state_and_preserves_poison() {
    assert_partial_game_failure(true, false).await;
}

#[tokio::test]
async fn refreshed_start_failure_without_poison_retires_partial_state() {
    assert_partial_game_failure(false, true).await;
}

#[tokio::test]
async fn refreshed_start_failure_with_poison_retires_partial_state() {
    assert_partial_game_failure(true, true).await;
}

async fn assert_partial_game_failure(poison: bool, start: bool) {
    let builds = Arc::new(AtomicUsize::new(0));
    let (produced, mut states) = tokio::sync::mpsc::unbounded_channel();
    let mut registry = GameRegistry::new();
    registry
        .register(PartialMutationHandler {
            start,
            poison,
            builds: builds.clone(),
            produced,
        })
        .unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "game-request-failure",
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
    assert_eq!(
        join(&mut owner, "failed-room", "owner").await["code"],
        WsResponseCode::JOINED as i32
    );
    let failed_state = states.try_recv().unwrap();
    let (mut guest, _) = connect_async(&url).await.unwrap();
    assert_eq!(
        join(&mut guest, "failed-room", "guest").await["code"],
        WsResponseCode::JOINED as i32
    );
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    assert_eq!(
        join(&mut healthy, "healthy-room", "healthy").await["code"],
        WsResponseCode::JOINED as i32
    );
    let healthy_state = states.try_recv().unwrap();
    let fail_route = if start {
        Routes::START as i32
    } else {
        FAIL_ROUTE
    };
    owner
        .send(Message::Text(
            serde_json::json!({
                "route":fail_route, "data":{"request_id":"partial-failure"},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = owner.next().await {
            if let Message::Text(text) = &frame {
                let message: Value = serde_json::from_str(text).unwrap();
                assert_ne!(
                    message["route"], fail_route,
                    "failed request cannot acknowledge success"
                );
            }
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed connection must close");
    assert!(
        !service.lock().await.room_exists("failed-room"),
        "a failed game request must retire partial state even without a poisoned lock"
    );
    assert_eq!(failed_state.is_poisoned(), poison);
    assert!(
        failed_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop_requested
    );
    assert!(!healthy_state.lock().unwrap().stop_requested);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = guest.next().await.unwrap().unwrap() {
                let message: Value = serde_json::from_str(&text).unwrap();
                if message["code"] == WsCode::DISBAND as i32 { break; }
                panic!("peer must receive DISBAND before any partial game or disconnect event: {message}");
            }
        }
    }).await.expect("remaining peer must receive DISBAND");
    let (mut recreated, _) = connect_async(&url).await.unwrap();
    let response = join(&mut recreated, "failed-room", "new-owner").await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    assert_eq!(response["data"]["self_position"], 0);
    assert_eq!(response["data"]["existing_members"], serde_json::json!([]));
    let rebuilt = states.try_recv().unwrap();
    assert_eq!(builds.load(Ordering::SeqCst), 3);
    assert!(!Arc::ptr_eq(&failed_state, &rebuilt));
    assert_eq!(
        join(&mut guest, "failed-room", "guest").await["code"],
        WsResponseCode::JOINED as i32
    );
    for client in [&mut guest, &mut recreated, &mut healthy] {
        assert_eq!(
            request(client, 5902, serde_json::json!({})).await["code"],
            WsResponseCode::OK as i32
        );
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
    assert!(rebuilt.lock().unwrap().stop_requested);
    assert!(healthy_state.lock().unwrap().stop_requested);
}

struct StopObserved {
    common: Common,
    stopped: Arc<tokio::sync::Notify>,
}

impl crate::GameState for StopObserved {
    fn shared_common_state(&self) -> Common {
        self.common.clone()
    }
    fn request_stop(&mut self) {
        self.common.lock().unwrap().request_stop();
        self.stopped.notify_one();
    }
}

fn join_service(room: &mut RoomService, session: SessionId) -> Dispatch {
    room.connect(session);
    room.handle_common_request(session, &ClientRequest {
        route: Routes::JOIN as i32,
        data: serde_json::json!({"game_id":GameId::LANDLORD as i32, "name":format!("user-{session}"), "password":"ordering"}),
    }, GameId::LANDLORD, || (GameSettings::new(1, 4), HashMap::new())).unwrap()
}

#[tokio::test]
async fn failed_game_request_keeps_room_locked_until_disband_is_queued_but_releases_handler() {
    let mut room = RoomService::default();
    join_service(&mut room, 1);
    join_service(&mut room, 2);
    let stopped = Arc::new(tokio::sync::Notify::new());
    let common = room.room_common_state("ordering").unwrap();
    room.set_room_game_state(
        "ordering",
        Box::new(StopObserved {
            common,
            stopped: stopped.clone(),
        }),
    );
    let room = Arc::new(Mutex::new(room));
    let (produced, _states) = tokio::sync::mpsc::unbounded_channel();
    let handler = Arc::new(Mutex::new(PartialMutationHandler {
        start: false,
        poison: false,
        builds: Arc::new(AtomicUsize::new(0)),
        produced,
    }));
    let (sender, mut receiver, _disconnected) = session_sender_channel(8);
    let senders = Arc::new(Mutex::new(HashMap::from([(2, sender)])));
    let blocked = senders.lock().await;
    let failed_room = room.clone();
    let failed_handler = handler.clone();
    let failed_senders = senders.clone();
    let task = tokio::spawn(async move {
        AssertUnwindSafe(async {
            let mut room = failed_room.lock().await;
            let mut handler = failed_handler.lock().await;
            let failure = crate::runtime::lifecycle::handle_game_request(
                &mut room,
                &mut *handler,
                1,
                ClientRequest {
                    route: FAIL_ROUTE,
                    data: serde_json::json!({}),
                },
                None,
            )
            .expect_err("fixture must fail");
            drop(handler);
            failure.retire(&mut room, &failed_senders, 1).await;
        })
        .catch_unwind()
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), stopped.notified())
        .await
        .unwrap();
    assert!(
        room.try_lock().is_err(),
        "same-room requests must wait for DISBAND enqueue"
    );
    assert!(
        handler.try_lock().is_ok(),
        "other rooms must not wait for the failed room's dispatch"
    );
    drop(blocked);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    {
        let mut room = room.lock().await;
        assert!(!room.room_exists("ordering"));
        assert_eq!(room.room_key_of(2), None);
        let dispatch = join_service(&mut room, 2);
        crate::runtime::deliver(dispatch, &senders).await.unwrap();
    }
    let Message::Text(disband) = receiver.recv().await.unwrap() else {
        panic!("text DISBAND")
    };
    let disband: Value = serde_json::from_str(&disband).unwrap();
    assert_eq!(disband["code"], WsCode::DISBAND as i32);
    assert!(disband.get("route").is_none());
    let Message::Text(joined) = receiver.recv().await.unwrap() else {
        panic!("text JOINED")
    };
    let joined: Value = serde_json::from_str(&joined).unwrap();
    assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
    assert_eq!(joined["route"], Routes::JOIN as i32);
    assert!(receiver.try_recv().is_err());
}
