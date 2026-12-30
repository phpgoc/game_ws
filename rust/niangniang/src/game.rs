use crate::core::Room;

use share_type_public::games::niangniang::*;
use share_type_public::{CommonEvent, GameId, Routes, WsCode, WsResponseCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use ws_common::{
    ClientRequest, CommonGameState, Delivery, Dispatch, GameHandler, GameSettings, GameState,
    OutboundPayload, RequestResponse, RoomService, SessionId, SessionSenders, SharedGameState,
};

type RoundHandle = Arc<Mutex<Round>>;
type Registry = Arc<Mutex<HashMap<String, RoundHandle>>>;
mod automatic;
use automatic::start_loop;

struct Round {
    core: Room,
    settled: bool,
    base: Arc<Mutex<CommonGameState>>,
    observed_paused: bool,
    snapshot_pending: bool,
    clock: ws_common::HumanTurnClock,
}
impl Round {
    fn take_over_expired_turn(
        &mut self,
        service: &RoomService,
        key: &str,
        dispatch: &mut Dispatch,
    ) {
        let Some(position) = self.clock.expired_seat() else {
            return;
        };
        let base = Arc::clone(&self.base);
        let mut common = base.lock().unwrap();
        if let Some(event) = common.take_over_timed_out_seat(position) {
            self.sync_presence(&common);
            drop(common);
            service.broadcast_connected(key, WsCode::AWAY as i32, event, dispatch);
        }
    }

    fn sync_presence(&mut self, common: &CommonGameState) {
        if cfg!(feature = "official") {
            self.clock.sync(
                common,
                self.core.playing_position(),
                tokio::time::Instant::now(),
            );
        }
        if self.observed_paused != common.paused {
            self.observed_paused = common.paused;
            self.core.invalidate_automatic_turn();
        }
        self.snapshot_pending |= self.core.sync_presence(common);
    }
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

fn responded(dispatch: &Dispatch, session: SessionId, route: i32, code: WsResponseCode) -> bool {
    dispatch.messages.iter().any(|message| {
        if message.recipient != session {
            return false;
        }
        let (response_route, response_code) = match &message.payload {
            OutboundPayload::Response(RequestResponse::WithData(reply)) => {
                (reply.route, reply.code)
            }
            OutboundPayload::Response(RequestResponse::WithoutData(reply)) => {
                (reply.route, reply.code)
            }
            _ => return false,
        };
        response_route == route && response_code as i32 == code as i32
    })
}

fn snapshot(service: &RoomService, key: &str, round: &mut Round, dispatch: &mut Dispatch) {
    round.snapshot_pending = false;
    for position in 0..round.core.player_count() {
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
        let configs = service.room_configs(&key).unwrap_or_default();
        let player_count = configs
            .get(PLAYER_COUNT_SETTING)
            .map_or(DEFAULT_PLAYER_COUNT, |&count| count as usize);
        {
            let base = common.lock().unwrap();
            if !valid_player_count(player_count)
                || base.players.len() != player_count
                || !(0..player_count).all(|p| base.players.contains_key(&p))
                || !base.disconnected_positions.is_empty()
                || (!cfg!(feature = "official") && !base.ai_positions.is_empty())
            {
                return service.error_response(session, route, WsResponseCode::NOT_IN_RANGE);
            }
        }
        // 连续局沿用同一场比赛、双方级数与下一局贡牌。
        if let Some(round) = self.state(&key) {
            let mut round = round.lock().unwrap();
            if round.core.next_round(&mut rand::rng()) {
                round.sync_presence(&common.lock().unwrap());
                let mut dispatch = Dispatch::default();
                service.push_ok_response(&mut dispatch, session, route);
                service.broadcast_connected(&key, WsCode::START as i32, (), &mut dispatch);
                snapshot(service, &key, &mut round, &mut dispatch);
                return dispatch;
            }
        }
        let decks = configs.get("deck_count").copied().unwrap_or(1);
        service.clear_room_game_state(&key);
        // A fresh common handle prevents delayed work from a previous round touching this one.
        let common = service
            .reset_room_common_state_for_new_game(&key)
            .expect("existing room");
        let names = {
            let base = common.lock().unwrap();
            (0..player_count)
                .map(|p| base.player_name(p))
                .collect::<Vec<_>>()
        };
        let core = Room::new(key.clone(), names, decks, &mut rand::rng());
        let round = Arc::new(Mutex::new(Round {
            core,
            settled: false,
            base: Arc::clone(&common),
            observed_paused: false,
            snapshot_pending: false,
            clock: Default::default(),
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
            round.sync_presence(&common.lock().unwrap());
            snapshot(service, &key, &mut round, &mut dispatch);
        }
        let guard = service.game_loop_guard(&key).expect("active game loop");
        if let (Some(service), Some(senders)) = (&self.service, &self.senders) {
            start_loop(
                key,
                common,
                round,
                Arc::clone(service),
                Arc::clone(senders),
                Arc::clone(&self.states),
                guard,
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
        let mut settings = GameSettings::new(DEFAULT_PLAYER_COUNT, DEFAULT_PLAYER_COUNT);
        settings
            .values
            .insert("deck_count".to_owned(), MIN_DECK_COUNT);
        settings
            .values
            .insert(PLAYER_COUNT_SETTING.to_owned(), DEFAULT_PLAYER_COUNT as i32);
        (
            settings,
            HashMap::from([
                (
                    "deck_count".to_owned(),
                    share_type_public::GameParam::Range(share_type_public::GameParamRange {
                        default: MIN_DECK_COUNT,
                        min: MIN_DECK_COUNT,
                        max: MAX_DECK_COUNT,
                    }),
                ),
                (
                    PLAYER_COUNT_SETTING.to_owned(),
                    share_type_public::GameParam::Range(share_type_public::GameParamRange {
                        default: DEFAULT_PLAYER_COUNT as i32,
                        min: DEFAULT_PLAYER_COUNT as i32,
                        max: MAX_PLAYER_COUNT as i32,
                    }),
                ),
            ]),
        )
    }
    #[cfg(feature = "official")]
    fn official_authorizer(&self) -> Option<fn(String) -> ws_common::JoinAuthorizationFuture> {
        Some(|session| Box::pin(crate::official::authorize_join(session)))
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
        let Some(common) = service.room_common_state(&key) else {
            return Dispatch::default();
        };
        let guard = round.lock();
        // 只借旧状态核对身份，不恢复中毒牌局；旧锁不能使新局请求异常。
        let round_common = match &guard {
            Ok(round) => &round.base,
            Err(error) => &error.get_ref().base,
        };
        if !Arc::ptr_eq(&common, round_common) {
            return service.error_response(session, request.route, WsResponseCode::NO_PERMISSION);
        }
        let mut round = guard.unwrap();
        {
            let base = common.lock().unwrap();
            if base.paused || base.stop_requested {
                return service.error_response(
                    session,
                    request.route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            round.sync_presence(&base);
        }
        if round.clock.expired_seat() == Some(position)
            || !round.core.apply(position, action.action)
        {
            return service.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE);
        }
        round.sync_presence(&common.lock().unwrap());
        let mut dispatch = Dispatch::default();
        service.push_ok_response(&mut dispatch, session, request.route);
        settle(service, &key, &mut round);
        snapshot(service, &key, &mut round, &mut dispatch);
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
                    if service.clear_room_game_state_if_same(&key, &base) {
                        service.broadcast_connected(&key, WsCode::GAME_OVER as i32, (), dispatch);
                    }
                }))
                .is_err()
            {
                ws_common::tracing::error!(key, "failed to clear stopped game room state");
            }
        }
        self.prune(service);
        // Successful AWAY/BACK requests only emit events; reject only explicit errors.
        let rejected = dispatch.messages.iter().any(|message| {
            if message.recipient != session {
                return false;
            }
            let (route, code) = match &message.payload {
                OutboundPayload::Response(RequestResponse::WithData(reply)) => {
                    (reply.route, reply.code)
                }
                OutboundPayload::Response(RequestResponse::WithoutData(reply)) => {
                    (reply.route, reply.code)
                }
                _ => return false,
            };
            route == request.route && !matches!(code, WsResponseCode::OK | WsResponseCode::JOINED)
        });
        if rejected || request.route == Routes::MESSAGE as i32 {
            return;
        }
        let Some(key) = service.room_key_of(session) else {
            return;
        };
        let Some(round_handle) = self.state(&key) else {
            return;
        };
        let is_join = request.route == Routes::JOIN as i32;
        if is_join && !responded(dispatch, session, request.route, WsResponseCode::JOINED) {
            return;
        }
        let Some(base) = service.room_common_state(&key) else {
            return;
        };
        let mut round = round_handle.lock().unwrap();
        // 结束后成功改变成员或设置才回到大厅，不向新玩家发送前任的手牌。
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
            if !is_join && !responded(dispatch, session, request.route, WsResponseCode::OK) {
                return;
            }
            drop(round);
            self.remove_state_if_same(&key, &round_handle);
            service.broadcast_connected(&key, WsCode::GAME_OVER as i32, (), dispatch);
            return;
        }
        round.sync_presence(&base.lock().unwrap());
        snapshot(service, &key, &mut round, dispatch);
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

#[cfg(test)]
#[path = "game/manual_control_tests.rs"]
mod manual_control_tests;

#[cfg(test)]
#[path = "game/identity_tests.rs"]
mod identity_tests;

#[cfg(test)]
#[path = "game/rejected_common_tests.rs"]
mod rejected_common_tests;
