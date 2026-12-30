use super::*;
use crate::{CommonGameState, GameState, SessionSenders};
use share_type_public::{GameParam, GameParamRange, Routes, WsCode};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};

type Common = Arc<StdMutex<CommonGameState>>;
type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

#[derive(Clone, Copy, Debug)]
enum Failure {
    PauseGuard,
    StartPauseGuard,
    MembershipRead,
    MembershipWrite,
    Pause,
    Resume,
    Away,
    Back,
    AddAi,
    RemoveAi,
    Swap,
    SettingBroadcast,
}

struct BrokenState {
    common: Common,
    failure: Failure,
    poison: bool,
    armed: AtomicBool,
    stopped: Arc<tokio::sync::Notify>,
}

impl BrokenState {
    fn mutate(&self, work: impl FnOnce(&mut CommonGameState)) {
        let mut common = self.common.lock().unwrap();
        work(&mut common);
        if self.poison {
            panic!("injected common mutation failure with lock");
        }
        drop(common);
        panic!("injected common mutation failure after lock release");
    }
}

impl GameState for BrokenState {
    fn is_paused(&self) -> bool {
        if matches!(self.failure, Failure::PauseGuard | Failure::StartPauseGuard) {
            self.mutate(|state| state.set_avatar(0, "partial-pause-guard"));
        }
        self.common.lock().unwrap().paused
    }
    fn is_ai_position(&self, position: usize) -> bool {
        if matches!(self.failure, Failure::MembershipRead) {
            self.mutate(|state| state.set_avatar(0, "partial-membership-read"));
        }
        self.common.lock().unwrap().is_ai_position(position)
    }
    fn set_member_position(&mut self, position: usize, enabled: bool) {
        if matches!(self.failure, Failure::MembershipWrite) {
            self.mutate(|state| {
                state.set_member_position(position, enabled);
            });
        }
        self.common
            .lock()
            .unwrap()
            .set_member_position(position, enabled);
    }
    fn request_stop(&mut self) {
        self.common.lock().unwrap().request_stop();
        self.stopped.notify_one();
    }
    fn shared_common_state(&self) -> Common {
        self.common.clone()
    }
    fn pause(&mut self) {
        if matches!(self.failure, Failure::Pause) {
            self.mutate(|state| state.pause());
        }
        self.common.lock().unwrap().pause();
    }
    fn resume(&mut self) {
        if matches!(self.failure, Failure::Resume) {
            self.mutate(|state| state.resume());
        }
        self.common.lock().unwrap().resume();
    }
    fn mark_away(&mut self, position: usize) {
        if matches!(self.failure, Failure::Away) {
            self.mutate(|state| {
                state.mark_away(position);
            });
        }
        self.common.lock().unwrap().mark_away(position);
    }
    fn clear_away_position(&mut self, position: usize) {
        if matches!(self.failure, Failure::Back) {
            self.mutate(|state| {
                state.away_positions.remove(&position);
            });
        }
        self.common.lock().unwrap().away_positions.remove(&position);
    }
    fn add_player(&mut self, position: usize, session: SessionId, name: &str) {
        if matches!(self.failure, Failure::AddAi) && !self.armed.swap(false, Ordering::SeqCst) {
            self.mutate(|state| state.add_player(position, session, name));
        }
        self.common
            .lock()
            .unwrap()
            .add_player(position, session, name);
    }
    fn remove_player(&mut self, position: usize) {
        if matches!(self.failure, Failure::RemoveAi) {
            self.mutate(|state| state.remove_player(position));
        }
        self.common.lock().unwrap().remove_player(position);
    }
    fn swap_player(&mut self, a: usize, b: usize) {
        if matches!(self.failure, Failure::Swap) {
            self.mutate(|state| state.swap_player(a, b));
        }
        self.common.lock().unwrap().swap_player(a, b);
    }
    fn players(&self) -> HashMap<usize, (SessionId, String)> {
        if matches!(self.failure, Failure::SettingBroadcast)
            && self.armed.swap(false, Ordering::SeqCst)
        {
            self.mutate(|state| state.set_avatar(0, "partial-setting-broadcast"));
        }
        self.common.lock().unwrap().players.clone()
    }
}

struct Handler {
    context: Option<tokio::sync::oneshot::Sender<SessionSenders>>,
    refresh_start: bool,
    game_calls: Arc<std::sync::atomic::AtomicUsize>,
}
impl GameHandler for Handler {
    fn authorize_join(
        &self,
        join: &share_type_public::WsJoinRequest,
    ) -> crate::JoinAuthorizationFuture {
        let user_id = self.refresh_start.then_some(match join.name.as_str() {
            "owner" => 17,
            "peer" => 18,
            "healthy" => 19,
            _ => 20,
        });
        let has_active_membership = self.refresh_start;
        Box::pin(async move {
            crate::JoinAuthorization {
                user_id,
                has_active_membership,
                ..crate::JoinAuthorization::ALLOW_NONMEMBER
            }
        })
    }
    fn requires_start_membership_refresh(&self) -> bool {
        self.refresh_start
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
    fn set_context(&mut self, senders: SessionSenders, _: Arc<Mutex<RoomService>>) {
        self.context.take().unwrap().send(senders).ok().unwrap();
    }
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn supports_ai_players(&self) -> bool {
        true
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (
            GameSettings::new(1, 4),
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
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        self.game_calls.fetch_add(1, Ordering::SeqCst);
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

async fn join(client: &mut Client, name: &str, key: &str) -> Value {
    request(client, Routes::JOIN as i32, serde_json::json!({
        "game_id":GameId::LANDLORD as i32, "name":name, "password":key, "session_id":format!("fixture-{name}"),
    })).await
}

#[tokio::test]
async fn game_pause_guard_failures_retire_partial_state_before_game_dispatch() {
    for poison in [false, true] {
        assert_common_failure(Failure::PauseGuard, poison).await;
    }
}

#[tokio::test]
async fn refreshed_start_pause_guard_failures_retire_partial_state() {
    for poison in [false, true] {
        assert_common_failure(Failure::StartPauseGuard, poison).await;
    }
}

#[tokio::test]
async fn refreshed_start_membership_callbacks_retire_partial_state() {
    for failure in [Failure::MembershipRead, Failure::MembershipWrite] {
        for poison in [false, true] {
            assert_common_failure(failure, poison).await;
        }
    }
}

#[tokio::test]
async fn failed_game_preflight_keeps_room_locked_until_disband_is_queued() {
    assert_common_failure_with_ordering(Failure::PauseGuard, false, true).await;
}

#[tokio::test]
async fn pause_callback_failure_without_poison_retires_the_partial_room() {
    assert_common_failure(Failure::Pause, false).await;
}

#[tokio::test]
async fn common_mutation_failure_keeps_room_locked_until_disband_is_queued() {
    assert_common_failure_with_ordering(Failure::Pause, false, true).await;
}

#[tokio::test]
async fn pause_callback_failure_with_poison_retires_the_partial_room() {
    assert_common_failure(Failure::Pause, true).await;
}

#[tokio::test]
async fn resume_callback_failures_retire_the_partial_room() {
    for poison in [false, true] {
        assert_common_failure(Failure::Resume, poison).await;
    }
}

#[tokio::test]
async fn away_callback_failures_retire_the_partial_room() {
    for poison in [false, true] {
        assert_common_failure(Failure::Away, poison).await;
    }
}

#[tokio::test]
async fn back_callback_failures_retire_the_partial_room() {
    for poison in [false, true] {
        assert_common_failure(Failure::Back, poison).await;
    }
}

#[tokio::test]
async fn add_ai_callback_failures_retire_the_partial_room() {
    for poison in [false, true] {
        assert_common_failure(Failure::AddAi, poison).await;
    }
}

#[tokio::test]
async fn remove_ai_callback_failures_retire_the_partial_room() {
    for poison in [false, true] {
        assert_common_failure(Failure::RemoveAi, poison).await;
    }
}

#[tokio::test]
async fn swap_callback_failures_retire_the_partial_room() {
    for poison in [false, true] {
        assert_common_failure(Failure::Swap, poison).await;
    }
}

#[tokio::test]
async fn setting_broadcast_callback_failures_do_not_acknowledge_partial_changes() {
    for poison in [false, true] {
        assert_common_failure(Failure::SettingBroadcast, poison).await;
    }
}

async fn assert_common_failure(failure: Failure, poison: bool) {
    assert_common_failure_with_ordering(failure, poison, false).await;
}

async fn assert_common_failure_with_ordering(failure: Failure, poison: bool, check_ordering: bool) {
    let (context, receiving_context) = tokio::sync::oneshot::channel();
    let game_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut registry = GameRegistry::new();
    registry
        .register(Handler {
            context: Some(context),
            refresh_start: matches!(
                failure,
                Failure::StartPauseGuard | Failure::MembershipRead | Failure::MembershipWrite
            ),
            game_calls: game_calls.clone(),
        })
        .unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let handler = registry.first_slot().unwrap().handler.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "common-mutation-failure",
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
    let senders = receiving_context.await.unwrap();
    let stopped = Arc::new(tokio::sync::Notify::new());
    let (mut actor, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    assert_eq!(
        join(&mut actor, "owner", "partial").await["code"],
        WsResponseCode::JOINED as i32
    );
    assert_eq!(
        join(&mut peer, "peer", "partial").await["code"],
        WsResponseCode::JOINED as i32
    );
    assert_eq!(
        join(&mut healthy, "healthy", "healthy").await["code"],
        WsResponseCode::JOINED as i32
    );
    // Drain the owner's earlier peer JOIN notification before arming failures.
    assert_eq!(
        request(&mut actor, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    let connected = service.lock().await.connected_session_ids("partial");
    let (route, data) = match failure {
        Failure::PauseGuard => (5903, serde_json::json!({})),
        Failure::StartPauseGuard | Failure::MembershipRead | Failure::MembershipWrite => {
            (Routes::START as i32, serde_json::json!({}))
        }
        Failure::Pause => (Routes::PAUSE as i32, serde_json::json!({})),
        Failure::Resume => (Routes::RESUME as i32, serde_json::json!({})),
        Failure::Away => (Routes::AWAY as i32, serde_json::json!({})),
        Failure::Back => (Routes::BACK as i32, serde_json::json!({})),
        Failure::AddAi => (Routes::ADD_AI as i32, serde_json::json!({"count":2})),
        Failure::RemoveAi => (Routes::REMOVE_AI as i32, serde_json::json!({"position":2})),
        Failure::Swap => (Routes::SWAP as i32, serde_json::json!({"a":1,"b":2})),
        Failure::SettingBroadcast => (
            Routes::SETTING as i32,
            serde_json::json!({"current_configs":{"rounds":4}}),
        ),
    };
    let common = {
        let mut room = service.lock().await;
        let common = room.room_common_state("partial").unwrap();
        {
            let mut state = common.lock().unwrap();
            if matches!(failure, Failure::Resume) {
                state.paused = true;
            }
            if matches!(failure, Failure::Back) {
                state.mark_away(0);
            }
            if matches!(failure, Failure::RemoveAi) {
                state.add_player(2, 999, "ai");
                state.mark_ai_position(2);
            }
        }
        if matches!(failure, Failure::Swap) {
            room.handle_common_request(999, &ClientRequest { route:Routes::JOIN as i32, data:serde_json::json!({
                "game_id":GameId::LANDLORD as i32, "name":"third", "password":"partial", "session_id":"fixture-third",
            }) }, GameId::LANDLORD, || (GameSettings::new(1,4), HashMap::new())).unwrap();
            assert_eq!(room.session_position(999), Some(2));
        }
        room.set_room_game_state(
            "partial",
            Box::new(BrokenState {
                common: common.clone(),
                failure,
                poison,
                armed: AtomicBool::new(true),
                stopped: stopped.clone(),
            }),
        );
        common
    };
    let blocked_senders = if check_ordering {
        Some(senders.lock().await)
    } else {
        None
    };
    actor
        .send(Message::Text(
            serde_json::json!({"route":route,"data":data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    if check_ordering {
        tokio::time::timeout(Duration::from_secs(2), stopped.notified())
            .await
            .unwrap();
        assert!(
            service.try_lock().is_err(),
            "same-room JOIN must wait for DISBAND enqueue"
        );
        assert!(
            handler.try_lock().is_ok(),
            "retirement must release the shared handler before waiting for senders"
        );
    }
    drop(blocked_senders);
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = actor.next().await {
            assert!(
                !matches!(frame, Message::Text(_)),
                "partial common mutation cannot publish an event or response: {frame:?}"
            );
        }
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed common request connection must close");
    assert_eq!(
        game_calls.load(Ordering::SeqCst),
        1,
        "failed preflight must not call the game handler"
    );
    assert!(
        !service.lock().await.room_exists("partial"),
        "{failure:?} failure must retire the partial room even without poison"
    );
    assert_eq!(common.is_poisoned(), poison);
    {
        let room = service.lock().await;
        for session in connected.into_iter().chain(std::iter::once(999)) {
            assert_eq!(room.room_key_of(session), None);
            assert_eq!(room.session_position(session), None);
        }
    }
    assert!(
        common
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop_requested
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = peer.next().await.unwrap().unwrap() {
                let event: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(
                    event["code"],
                    WsCode::DISBAND as i32,
                    "no partial mutation events: {event}"
                );
                break;
            }
        }
    })
    .await
    .expect("peer must receive DISBAND");
    assert_eq!(
        request(&mut healthy, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    let response = join(&mut peer, "new-owner", "partial").await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    assert_eq!(response["data"]["self_position"], 0);
    assert_eq!(response["data"]["existing_members"], serde_json::json!([]));
    let rebuilt = service.lock().await.room_common_state("partial").unwrap();
    assert!(!Arc::ptr_eq(&common, &rebuilt));
    assert!(!rebuilt.lock().unwrap().stop_requested);
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}
