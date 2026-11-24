use crate::core::Room;

use share_type_public::games::niangniang::*;
use share_type_public::{CommonEvent, GameId, Routes, WsCode, WsResponseCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use ws_common::{
    ClientRequest, CommonGameState, Delivery, Dispatch, GameHandler, GameSettings, GameState,
    OutboundPayload, RequestResponse, RoomService, SessionId, SessionSenders, SharedGameState,
};

type RoundHandle = Arc<Mutex<Round>>;
type Registry = Arc<Mutex<HashMap<String, RoundHandle>>>;
struct Round {
    core: Room,
    settled: bool,
    base: Arc<Mutex<CommonGameState>>,
}
struct RunningState {
    common: Arc<Mutex<CommonGameState>>,
}
impl GameState for RunningState {
    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        Arc::clone(&self.common)
    }
    fn can_accept_players(&self) -> bool {
        false
    }
}
#[derive(Default)]
pub struct NiangniangHandler {
    states: Registry,
    senders: Option<SessionSenders>,
    service: Option<Arc<AsyncMutex<RoomService>>>,
}
fn event<T: serde::Serialize>(dispatch: &mut Dispatch, recipient: SessionId, code: i32, value: T) {
    dispatch.messages.push(Delivery {
        recipient,
        payload: OutboundPayload::Event(CommonEvent {
            code,
            data: serde_json::to_value(value).expect("serializable game event"),
        }),
    });
}
fn snapshot(service: &RoomService, key: &str, round: &Round, dispatch: &mut Dispatch) {
    for position in 0..4 {
        let state = round.core.state_for(position);
        for recipient in service.connected_session_ids_for_position(key, position) {
            event(dispatch, recipient, NiangniangWsCode::STATE as i32, &state);
        }
    }
}
fn settle(service: &mut RoomService, key: &str, round: &mut Round) {
    if round.core.phase == NiangniangPhase::MATCH_OVER && !round.settled {
        round.settled = true;
        crate::official::settle_round(service, key, &round.core.state_for(0));
        service.clear_room_game_state(key);
    }
}
impl NiangniangHandler {
    fn state(&self, key: &str) -> Option<RoundHandle> {
        self.states.lock().unwrap().get(key).cloned()
    }

    fn remove_state_if_same(&self, key: &str, expected: &RoundHandle) {
        let mut states = self.states.lock().unwrap();
        if states
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            states.remove(key);
        }
    }

    fn prune(&self, service: &RoomService) {
        let states = self
            .states
            .lock()
            .unwrap()
            .iter()
            .map(|(key, round)| (key.clone(), Arc::clone(round)))
            .collect::<Vec<_>>();
        for (key, round) in states {
            // 先释放索引锁，再读取单房状态或调用游戏回调，避免异常扩散。
            let common = round.lock().ok().map(|round| Arc::clone(&round.base));
            if common.is_none() {
                ws_common::tracing::error!(key, "discarding poisoned game state from registry");
            }
            let keep = common.is_some_and(|common| {
                let running = match common.lock() {
                    Ok(base) => !base.stop_requested(),
                    Err(_) => {
                        ws_common::tracing::error!(
                            key,
                            "discarding game with poisoned common state"
                        );
                        false
                    }
                };
                running
                    && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        service.room_common_state(&key)
                    }))
                    .map_or_else(
                        |_| {
                            ws_common::tracing::error!(key, "failed to inspect game room state");
                            false
                        },
                        |base| base.is_some_and(|base| Arc::ptr_eq(&base, &common)),
                    )
            });
            if !keep {
                self.remove_state_if_same(&key, &round);
            }
        }
    }
    fn start(&mut self, service: &mut RoomService, session: SessionId) -> Dispatch {
        self.prune(service);
        let route = Routes::START as i32;
        if service.session_position(session) != Some(0) {
            return service.error_response(session, route, WsResponseCode::NO_PERMISSION);
        }
        let Some(key) = service.room_key_of(session) else {
            return service.error_response(session, route, WsResponseCode::NOT_IN_RANGE);
        };
        if self
            .state(&key)
            .is_some_and(|r| r.lock().unwrap().core.phase == NiangniangPhase::PLAY)
        {
            return service.error_response(session, route, WsResponseCode::NO_PERMISSION);
        }
        let Some(common) = service.room_common_state(&key) else {
            return Dispatch::default();
        };
        {
            let base = common.lock().unwrap();
            if base.players.len() != 4
                || !(0..4).all(|p| base.players.contains_key(&p))
                || !base.disconnected_positions.is_empty()
                || (!cfg!(feature = "official") && !base.ai_positions.is_empty())
            {
                return service.error_response(session, route, WsResponseCode::NOT_IN_RANGE);
            }
        }
        if cfg!(feature = "official")
            && service.room_position_has_membership_record(&key, 0)
            && !service.room_position_has_active_membership(&key, 0)
        {
            return service.error_response(session, route, WsResponseCode::NO_PERMISSION);
        }
        // 连续局沿用同一场比赛、双方级数与下一局贡牌。
        if let Some(round) = self.state(&key) {
            let mut round = round.lock().unwrap();
            if round.core.next_round(&mut rand::rng()) {
                round.core.sync_presence(&common.lock().unwrap());
                let mut dispatch = Dispatch::default();
                service.push_ok_response(&mut dispatch, session, route);
                service.broadcast_connected(&key, WsCode::START as i32, (), &mut dispatch);
                snapshot(service, &key, &round, &mut dispatch);
                return dispatch;
            }
        }
        let decks = service
            .room_configs(&key)
            .and_then(|c| c.get("deck_count").copied())
            .unwrap_or(1);
        service.clear_room_game_state(&key);
        // A fresh common handle prevents delayed work from a previous round touching this one.
        let common = service
            .reset_room_common_state_for_new_game(&key)
            .expect("existing room");
        let names = {
            let base = common.lock().unwrap();
            std::array::from_fn(|p| base.player_name(p))
        };
        let core = Room::new(key.clone(), names, decks, &mut rand::rng());
        let round = Arc::new(Mutex::new(Round {
            core,
            settled: false,
            base: Arc::clone(&common),
        }));
        service.set_room_game_state(
            &key,
            Box::new(RunningState {
                common: Arc::clone(&common),
            }),
        );
        self.states
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::clone(&round));
        crate::official::create_match(service, &key);
        let mut dispatch = Dispatch::default();
        service.push_ok_response(&mut dispatch, session, route);
        service.broadcast_connected(&key, WsCode::START as i32, (), &mut dispatch);
        {
            let mut round = round.lock().unwrap();
            round.core.sync_presence(&common.lock().unwrap());
            snapshot(service, &key, &round, &mut dispatch);
        }
        if let (Some(service), Some(senders)) = (&self.service, &self.senders) {
            start_loop(
                key,
                common,
                round,
                Arc::clone(service),
                Arc::clone(senders),
                Arc::clone(&self.states),
            );
        }
        dispatch
    }
}
impl GameHandler for NiangniangHandler {
    fn supports_ai_players(&self) -> bool {
        cfg!(feature = "official")
    }

    fn game_id(&self) -> GameId {
        GameId::NIANGNIANG
    }
    fn build_game_state(&self) -> Box<dyn GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        {
            let mut settings = GameSettings::new(4, 4);
            settings.values.insert("deck_count".to_owned(), 1);
            (
                settings,
                HashMap::from([(
                    "deck_count".to_owned(),
                    share_type_public::GameParam::Range(share_type_public::GameParamRange {
                        default: 1,
                        min: 1,
                        max: 2,
                    }),
                )]),
            )
        }
    }
    fn authorize_join(
        &self,
        join: &share_type_public::WsJoinRequest,
    ) -> ws_common::JoinAuthorizationFuture {
        #[cfg(feature = "official")]
        {
            Box::pin(crate::official::authorize_join(join.session_id.clone()))
        }
        #[cfg(not(feature = "official"))]
        {
            let _ = join;
            Box::pin(async { ws_common::JoinAuthorization::ALLOW_NONMEMBER })
        }
    }
    fn set_context(&mut self, senders: SessionSenders, service: Arc<AsyncMutex<RoomService>>) {
        self.senders = Some(senders);
        self.service = Some(service);
    }
    fn handle_game_request(
        &mut self,
        service: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        if request.route == Routes::START as i32 {
            return self.start(service, session);
        }
        if request.route != NiangniangRoutes::ACTION as i32 {
            return service.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE);
        }
        let Some(key) = service.room_key_of(session) else {
            return service.error_response(session, request.route, WsResponseCode::NO_PERMISSION);
        };
        let Some(position) = service.session_position(session) else {
            return Dispatch::default();
        };
        let Ok(action) = serde_json::from_value::<NiangniangActionRequest>(request.data) else {
            return service.error_response(session, request.route, WsResponseCode::ERROR_FORMAT);
        };
        let Some(round) = self.state(&key) else {
            return service.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE);
        };
        let mut round = round.lock().unwrap();
        let Some(common) = service.room_common_state(&key) else {
            return Dispatch::default();
        };
        {
            let base = common.lock().unwrap();
            if base.paused || base.stop_requested {
                return service.error_response(
                    session,
                    request.route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            round.core.sync_presence(&base);
        }
        if !round.core.apply(position, action.action) {
            return service.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE);
        }
        let mut dispatch = Dispatch::default();
        service.push_ok_response(&mut dispatch, session, request.route);
        settle(service, &key, &mut round);
        snapshot(service, &key, &round, &mut dispatch);
        dispatch
    }
    fn after_common_request(
        &mut self,
        service: &mut RoomService,
        session: SessionId,
        request: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        // QUIT uses common stop_requested; clear the hand immediately so a new player can fill the room.
        let states = self
            .states
            .lock()
            .unwrap()
            .iter()
            .map(|(key, round)| (key.clone(), Arc::clone(round)))
            .collect::<Vec<_>>();
        for (key, round) in states {
            let base = round.lock().ok().map(|round| Arc::clone(&round.base));
            let Some(base) = base else {
                continue;
            };
            let stopped = base.lock().is_ok_and(|base| base.stop_requested());
            if stopped
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    service.clear_room_game_state_if_same(&key, &base);
                    service.broadcast_connected(&key, WsCode::GAME_OVER as i32, (), dispatch);
                }))
                .is_err()
            {
                ws_common::tracing::error!(key, "failed to clear stopped game room state");
            }
        }
        self.prune(service);
        let Some(key) = service.room_key_of(session) else {
            return;
        };
        let Some(round_handle) = self.state(&key) else {
            return;
        };
        if request.route == Routes::JOIN as i32 {
            let joined = dispatch.messages.iter().any(|m| m.recipient == session && matches!(&m.payload,
                OutboundPayload::Response(RequestResponse::WithData(r)) if r.route == Routes::JOIN as i32 && r.code as i32 == WsResponseCode::JOINED as i32));
            if !joined {
                return;
            }
        }
        let Some(base) = service.room_common_state(&key) else {
            return;
        };
        let mut round = round_handle.lock().unwrap();
        // 结束后改变成员或设置即回到大厅，不向新玩家发送前任的手牌。
        if round.core.phase == NiangniangPhase::MATCH_OVER
            && [
                Routes::JOIN,
                Routes::SETTING,
                Routes::ADD_AI,
                Routes::REMOVE_AI,
                Routes::SWAP,
            ]
            .iter()
            .any(|route| *route as i32 == request.route)
        {
            drop(round);
            self.remove_state_if_same(&key, &round_handle);
            service.broadcast_connected(&key, WsCode::GAME_OVER as i32, (), dispatch);
            return;
        }
        round.core.sync_presence(&base.lock().unwrap());
        snapshot(service, &key, &round, dispatch);
    }
}
fn start_loop(
    key: String,
    common: Arc<Mutex<CommonGameState>>,
    round: RoundHandle,
    room_service: Arc<AsyncMutex<RoomService>>,
    senders: SessionSenders,
    states: Registry,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(700)).await;
            let mut service = room_service.lock().await;
            if !states
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|r| Arc::ptr_eq(r, &round))
            {
                break;
            }
            if !service
                .room_common_state(&key)
                .is_some_and(|b| Arc::ptr_eq(&b, &common))
            {
                break;
            }
            let (stop, paused) = {
                let base = common.lock().unwrap();
                (base.stop_requested, base.paused)
            };
            let mut dispatch = Dispatch::default();
            if stop {
                service.clear_room_game_state_if_same(&key, &common);
                service.broadcast_connected(&key, WsCode::GAME_OVER as i32, (), &mut dispatch);
            } else if !paused {
                let mut round = round.lock().unwrap();
                let presence = round.core.sync_presence(&common.lock().unwrap());
                let action = round.core.automatic_step();
                if action {
                    settle(&mut service, &key, &mut round);
                }
                if presence || action {
                    snapshot(&service, &key, &round, &mut dispatch);
                }
            }
            deliver(&senders, dispatch).await;
            drop(service);
            if stop {
                break;
            }
        }
        let mut states = states.lock().unwrap();
        if states.get(&key).is_some_and(|r| Arc::ptr_eq(r, &round)) {
            states.remove(&key);
        }
    });
}

async fn deliver(senders: &SessionSenders, dispatch: Dispatch) {
    if dispatch.messages.is_empty() {
        return;
    }
    let senders = senders.lock().await;
    for delivery in dispatch.messages {
        if let Some(sender) = senders.get(&delivery.recipient)
            && let Ok(frame) = ws_common::to_text_message(&delivery.payload)
        {
            let _ = sender.send(frame);
        }
    }
}

#[cfg(test)]
#[path = "game/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "game/pruning_tests.rs"]
mod pruning_tests;

#[cfg(test)]
#[path = "game/ordering_tests.rs"]
mod ordering_tests;
