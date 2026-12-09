use std::collections::HashMap;

use std::sync::{Arc, Mutex};

use share_type_public::{
    DominoesActionSource, DominoesNoPlayableTiles, DominoesPhase, DominoesRoutes, DominoesRule,
    DominoesWsCode, GameId, Routes, WsCode, WsDominoesDealEvent, WsDominoesDrawEvent,
    WsDominoesDrawnTileEvent, WsDominoesGameOverEvent, WsDominoesHandState, WsDominoesPassEvent,
    WsDominoesPlayEvent, WsDominoesPlayRequest, WsDominoesRoundOverEvent,
    WsDominoesRoundStartEvent, WsDominoesStarterSelectRequest, WsDominoesStarterSelectedEvent,
    WsDominoesTableSnapshotEvent, WsDominoesTurnEvent, WsReJoinResponse, WsResponseCode,
};
use tokio::sync::Mutex as AsyncMutex;
use ws_common::{
    ClientRequest, Delivery, Dispatch, GameHandler, OutboundPayload, RequestResponse, RoomService,
    SessionId, SessionSenders, SharedGameState,
};

use crate::action::{self, ActionEvent, ActionOutcome};
use crate::core::{CoreError, DominoesRoundState, RoundResult, StarterSelectionResult};
use crate::game_loop::start_game_loop;
use crate::game_setting::{
    KEY_NO_PLAYABLE_TILES, KEY_RULE, KEY_SETTLEMENT_TIME, KEY_TARGET_SCORE,
    build_dominoes_settings, no_playable_from_config, rule_from_config,
    settlement_time_from_config, target_from_config,
};
use crate::game_state::DominoesGameState;

pub(crate) type StateHandle = Arc<Mutex<DominoesRoundState>>;
pub(crate) type StateRegistry = Arc<Mutex<HashMap<String, StateHandle>>>;

pub struct DominoesGameHandler {
    states: StateRegistry,
    senders: Option<SessionSenders>,
    room_service: Option<Arc<AsyncMutex<RoomService>>>,
    rng_seed: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct RoundStartBundle {
    pub event: WsDominoesRoundStartEvent,
    pub deals: Vec<(usize, WsDominoesDealEvent)>,
    pub snapshot: WsDominoesTableSnapshotEvent,
    pub hands: Vec<(usize, WsDominoesHandState)>,
}

fn state_matches_common(
    state: &StateHandle,
    common: &Arc<Mutex<ws_common::CommonGameState>>,
) -> bool {
    let state = state.lock();
    let state_common = match &state {
        Ok(state) => &state.base,
        Err(error) => &error.get_ref().base,
    };
    if !Arc::ptr_eq(state_common, common) {
        return false;
    }
    // An identity match must still reject the current poisoned instance.
    let state = state.expect("dominoes state lock");
    drop(state.base.lock().unwrap());
    true
}

fn join_succeeded(dispatch: &Dispatch, session_id: SessionId) -> bool {
    dispatch.messages.iter().any(|message| {
        message.recipient == session_id
            && matches!(
                &message.payload,
                OutboundPayload::Response(RequestResponse::WithData(response))
                    if response.route == Routes::JOIN as i32
                        && response.code as i32 == WsResponseCode::JOINED as i32
            )
    })
}

impl DominoesGameHandler {
    /// 构造使用固定随机种子的服务端，供可复现的完整对局测试使用。
    pub fn with_rng_seed(seed: u64) -> Self {
        Self {
            rng_seed: Some(seed.max(1)),
            ..Self::default()
        }
    }

    fn state_for_room(&self, room_service: &RoomService, room_key: &str) -> Option<StateHandle> {
        let state = self
            .states
            .lock()
            .expect("dominoes registry lock")
            .get(room_key)
            .cloned()?;
        let common = room_service.room_common_state(room_key)?;
        if state_matches_common(&state, &common) {
            Some(state)
        } else {
            self.remove_state_if_same(room_key, &state);
            None
        }
    }

    fn remove_state_if_same(&self, room_key: &str, expected: &StateHandle) {
        let mut states = self.states.lock().expect("dominoes registry lock");
        if states
            .get(room_key)
            .is_some_and(|state| Arc::ptr_eq(state, expected))
        {
            states.remove(room_key);
        }
    }

    fn prune_stale_states(&self, room_service: &mut RoomService) {
        let states = self
            .states
            .lock()
            .expect("dominoes registry lock")
            .iter()
            .map(|(key, state)| (key.clone(), Arc::clone(state)))
            .collect::<Vec<_>>();
        for (room_key, state) in states {
            let inspected = (|| {
                let state = state.lock().ok()?;
                let common = state.base.lock().ok()?;
                let obsolete = common.stop_requested()
                    || (state.phase == DominoesPhase::GameOver
                        && !state.has_same_participants(&common));
                Some((Arc::clone(&state.base), obsolete))
            })();
            let Some((common, obsolete)) = inspected else {
                ws_common::tracing::error!(
                    room_key,
                    "discarding poisoned dominoes state from registry"
                );
                self.remove_state_if_same(&room_key, &state);
                continue;
            };
            // 游戏回调在索引和单房状态锁之外执行，单房失败不打断整批清理。
            let current = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                room_service.room_common_state(&room_key)
            }));
            let same_room = match current {
                Ok(current) => current.is_some_and(|current| Arc::ptr_eq(&current, &common)),
                Err(_) => {
                    ws_common::tracing::error!(room_key, "failed to inspect dominoes room state");
                    false
                }
            };
            if same_room && !obsolete {
                continue;
            }
            self.remove_state_if_same(&room_key, &state);
            if same_room && obsolete {
                // 旧座位的私牌、比分和胜者不能归给新人，且不能清理同名新房间。
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    room_service.clear_room_game_state_if_same(&room_key, &common);
                }))
                .is_err()
                {
                    ws_common::tracing::error!(
                        room_key,
                        "failed to clear obsolete dominoes room state"
                    );
                }
            }
        }
    }

    fn configs(
        room_service: &RoomService,
        room_key: &str,
    ) -> (DominoesRule, DominoesNoPlayableTiles, i32, u32) {
        let configs = room_service.room_configs(room_key).unwrap_or_default();
        (
            rule_from_config(configs.get(KEY_RULE).copied().unwrap_or_default()),
            no_playable_from_config(
                configs
                    .get(KEY_NO_PLAYABLE_TILES)
                    .copied()
                    .unwrap_or_default(),
            ),
            target_from_config(configs.get(KEY_TARGET_SCORE).copied().unwrap_or_default()),
            settlement_time_from_config(configs.get(KEY_SETTLEMENT_TIME).copied().unwrap_or(4)),
        )
    }

    fn start(&mut self, room_service: &mut RoomService, session_id: SessionId) -> Dispatch {
        let route = Routes::START as i32;
        if room_service.session_position(session_id) != Some(0) {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let mut dispatch = Dispatch::default();
        if !room_service.require_room_membership(session_id, route, &mut dispatch) {
            return dispatch;
        }
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        };
        if let Some(state) = self.state_for_room(room_service, &room_key) {
            let phase = state.lock().expect("dominoes state lock").phase;
            if phase != DominoesPhase::GameOver {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            self.remove_state_if_same(&room_key, &state);
            room_service.clear_room_game_state(&room_key);
        }
        if !room_service.room_is_ready_to_start(&room_key) {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        }
        if cfg!(feature = "official")
            && room_service.room_position_has_membership_record(&room_key, 0)
            && !room_service.room_position_has_active_membership(&room_key, 0)
        {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        // 复用其他游戏的重开流程，保留成员/托管信息，让旧循环继续持有原停止状态。
        let Some(common) = room_service.reset_room_common_state_for_new_game(&room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        };
        let (rule, no_playable_tiles, target_score, settlement_time) =
            Self::configs(room_service, &room_key);
        let round_result = match self.rng_seed {
            Some(seed) => DominoesRoundState::new_with_seed(
                common,
                rule,
                no_playable_tiles,
                target_score,
                seed,
            ),
            None => DominoesRoundState::new(common, rule, no_playable_tiles, target_score),
        };
        let mut round = match round_result {
            Ok(round) => round,
            Err(_) => {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NOT_IN_RANGE,
                );
            }
        };
        if round.start_new_game_pending().is_err() {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        }
        round.set_settlement_time_seconds(settlement_time);
        let round = DominoesGameState::new(round);
        let state = Arc::clone(&round.inner);
        room_service.set_room_game_state(&room_key, Box::new(round));
        self.states
            .lock()
            .expect("dominoes registry lock")
            .insert(room_key.clone(), Arc::clone(&state));
        crate::official::create_match(room_service, &room_key);

        if let (Some(room_service_arc), Some(senders)) =
            (self.room_service.as_ref(), self.senders.as_ref())
        {
            start_game_loop(
                room_key.clone(),
                Arc::clone(&state),
                Arc::clone(room_service_arc),
                Arc::clone(senders),
                Arc::clone(&self.states),
                room_service
                    .game_loop_guard(&room_key)
                    .expect("active game loop"),
            );
        }

        let state_guard = state.lock().expect("dominoes state lock");
        append_snapshot_and_turn(
            room_service,
            &room_key,
            &state_guard.table_snapshot(),
            &mut dispatch,
        );
        drop(state_guard);
        room_service.broadcast_connected(
            &room_key,
            WsCode::START as i32,
            serde_json::json!({}),
            &mut dispatch,
        );
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn human_action_allowed(state: &DominoesRoundState, position: usize) -> bool {
        let common = state.base.lock().expect("dominoes common state lock");
        state.remaining_seconds > 0
            && !common.paused
            && !common.stop_requested
            && !common.is_ai_position(position)
            && !common.is_ai_takeover_position(position)
            && !common.is_away(position)
            && !common.is_disconnected(position)
    }

    fn play_tile(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: serde_json::Value,
    ) -> Dispatch {
        let route = DominoesRoutes::PLAY_TILE as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Ok(request) = RoomService::parse_payload::<WsDominoesPlayRequest>(data) else {
            return room_service.error_response(session_id, route, WsResponseCode::ERROR_FORMAT);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        };
        let Some(state) = self.state_for_room(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        let outcome = {
            let mut state = state.lock().expect("dominoes state lock");
            if !Self::human_action_allowed(&state, position) {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            match action::play(
                &mut state,
                position,
                request.tile_id,
                request.endpoint_id,
                DominoesActionSource::Human,
            ) {
                Ok(outcome) => outcome,
                Err(error) => {
                    return room_service.error_response(session_id, route, map_error(error));
                }
            }
        };
        let mut dispatch = Dispatch::default();
        append_action_outcome(room_service, &room_key, outcome, &mut dispatch);
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn draw_tile(&self, room_service: &mut RoomService, session_id: SessionId) -> Dispatch {
        let route = DominoesRoutes::DRAW_TILE as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        };
        let Some(state) = self.state_for_room(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        let outcome = {
            let mut state = state.lock().expect("dominoes state lock");
            if !Self::human_action_allowed(&state, position) {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            match action::draw(&mut state, position, DominoesActionSource::Human) {
                Ok(outcome) => outcome,
                Err(error) => {
                    return room_service.error_response(session_id, route, map_error(error));
                }
            }
        };
        let mut dispatch = Dispatch::default();
        append_action_outcome(room_service, &room_key, outcome, &mut dispatch);
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn pass(&self, room_service: &mut RoomService, session_id: SessionId) -> Dispatch {
        let route = DominoesRoutes::PASS as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        };
        let Some(state) = self.state_for_room(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        let outcome = {
            let mut state = state.lock().expect("dominoes state lock");
            if !Self::human_action_allowed(&state, position) {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            match action::pass(&mut state, position, DominoesActionSource::Human) {
                Ok(outcome) => outcome,
                Err(error) => {
                    return room_service.error_response(session_id, route, map_error(error));
                }
            }
        };
        let mut dispatch = Dispatch::default();
        append_action_outcome(room_service, &room_key, outcome, &mut dispatch);
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn select_starter(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: serde_json::Value,
    ) -> Dispatch {
        let route = DominoesRoutes::SELECT_STARTER as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Ok(request) = RoomService::parse_payload::<WsDominoesStarterSelectRequest>(data) else {
            return room_service.error_response(session_id, route, WsResponseCode::ERROR_FORMAT);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        };
        let Some(state) = self.state_for_room(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        let result = {
            let mut state = state.lock().expect("dominoes state lock");
            if !Self::human_action_allowed(&state, position) {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            match state.select_starter_slot(position, request.slot_index as usize) {
                Ok(result) => result,
                Err(error) => {
                    return room_service.error_response(session_id, route, map_error(error));
                }
            }
        };
        let mut dispatch = Dispatch::default();
        append_starter_selected(
            room_service,
            &room_key,
            result,
            DominoesActionSource::Human,
            &mut dispatch,
        );
        if result.starter_position.is_some() {
            let state = state.lock().expect("dominoes state lock");
            append_round_start_bundle(
                room_service,
                &room_key,
                round_start_bundle(&state),
                &mut dispatch,
            );
        } else {
            let state = state.lock().expect("dominoes state lock");
            append_snapshot_and_turn(
                room_service,
                &room_key,
                &state.table_snapshot(),
                &mut dispatch,
            );
        }
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn append_current_snapshot(
        &self,
        room_service: &RoomService,
        room_key: &str,
        dispatch: &mut Dispatch,
    ) {
        let Some(state) = self.state_for_room(room_service, room_key) else {
            return;
        };
        let (snapshot, hands) = {
            let state = state.lock().expect("dominoes state lock");
            (
                state.table_snapshot(),
                state
                    .positions
                    .iter()
                    .map(|position| (*position, state.hand_state(*position)))
                    .collect(),
            )
        };
        append_snapshot_and_turn(room_service, room_key, &snapshot, dispatch);
        append_hand_states(room_service, room_key, hands, dispatch);
    }
}

impl Default for DominoesGameHandler {
    fn default() -> Self {
        Self {
            states: Arc::new(Mutex::new(HashMap::new())),
            senders: None,
            room_service: None,
            rng_seed: None,
        }
    }
}

impl GameHandler for DominoesGameHandler {
    fn supports_ai_players(&self) -> bool {
        cfg!(feature = "official")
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

    fn requires_start_membership_refresh(&self) -> bool {
        cfg!(feature = "official")
    }

    fn refresh_start_membership(
        &self,
        identity: ws_common::OfficialStartIdentity,
    ) -> ws_common::StartAuthorizationFuture {
        #[cfg(feature = "official")]
        {
            Box::pin(crate::official::authorize_start(identity))
        }
        #[cfg(not(feature = "official"))]
        {
            let _ = identity;
            Box::pin(async { false })
        }
    }

    fn after_common_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        if matches!(request.route, route if route == Routes::JOIN as i32
            || route == Routes::ADD_AI as i32 || route == Routes::REMOVE_AI as i32
            || route == Routes::SWAP as i32)
        {
            self.prune_stale_states(room_service);
        }
        if matches!(
            request.route,
            route if route == Routes::QUIT as i32 || route == Routes::DISBAND as i32
        ) {
            self.prune_stale_states(room_service);
            return;
        }

        // Successful AWAY/BACK requests only emit events; reject only explicit errors.
        let rejected = dispatch.messages.iter().any(|message| {
            if message.recipient != session_id {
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
        if rejected {
            return;
        }
        if request.route == Routes::JOIN as i32 && join_succeeded(dispatch, session_id) {
            let Some(room_key) = room_service.room_key_of(session_id) else {
                return;
            };
            let position = room_service
                .session_position(session_id)
                .unwrap_or_default();
            #[cfg(feature = "official")]
            for message in &mut dispatch.messages {
                if message.recipient != session_id {
                    continue;
                }
                let OutboundPayload::Response(RequestResponse::WithData(response)) =
                    &mut message.payload
                else {
                    continue;
                };
                if response.route == Routes::JOIN as i32
                    && response.code as i32 == WsResponseCode::JOINED as i32
                {
                    response.data["active_membership"] = serde_json::Value::Bool(
                        room_service.room_position_has_active_membership(&room_key, position),
                    );
                }
            }
            let Some(state) = self.state_for_room(room_service, &room_key) else {
                return;
            };
            let (table, hand) = {
                let state = state.lock().expect("dominoes state lock");
                (state.table_snapshot(), state.hand_state(position))
            };
            let rejoin = WsReJoinResponse {
                other_cards_numbers: HashMap::new(),
                player_scores: HashMap::new(),
                my_cards: Vec::new(),
                now_playing: table.current_position,
                phase: table.phase as i32,
                landlord_position: None,
                score: 0,
                hidden_cards: Vec::new(),
                last_play_position: table.last_play_position,
                last_play: Vec::new(),
                dominoes: Some(share_type_public::WsDominoesReJoinResponse {
                    table: table.clone(),
                    hand,
                }),
            };
            for message in &mut dispatch.messages {
                if message.recipient != session_id {
                    continue;
                }
                let OutboundPayload::Response(RequestResponse::WithData(response)) =
                    &mut message.payload
                else {
                    continue;
                };
                if response.route == Routes::JOIN as i32
                    && response.code as i32 == WsResponseCode::JOINED as i32
                {
                    response.data["rejoin_data"] =
                        serde_json::to_value(rejoin.clone()).unwrap_or_default();
                }
            }
            let state = state.lock().expect("dominoes state lock");
            if let Some(result) = state.last_round_result.as_ref() {
                dispatch.messages.push(Delivery {
                    recipient: session_id,
                    payload: OutboundPayload::Event(share_type_public::CommonEvent {
                        code: DominoesWsCode::ROUND_OVER as i32,
                        data: serde_json::to_value(round_over_event(&table, result))
                            .unwrap_or_default(),
                    }),
                });
                if result.game_over {
                    dispatch.messages.push(Delivery {
                        recipient: session_id,
                        payload: OutboundPayload::Event(share_type_public::CommonEvent {
                            code: DominoesWsCode::GAME_OVER as i32,
                            data: serde_json::to_value(game_over_event(&table, result))
                                .unwrap_or_default(),
                        }),
                    });
                }
            }
            drop(state);
            if dispatch.messages.iter().any(|message| {
                matches!(&message.payload, OutboundPayload::Event(event)
                    if event.code == WsCode::JOIN as i32)
            }) {
                // 真正重连可能恢复当前玩家的完整倒计时，其他座位也立即收到
                // 同一 revision；同连接重复 JOIN 保持只读恢复。
                append_snapshot_and_turn(room_service, &room_key, &table, dispatch);
            }
            return;
        }

        if matches!(
            request.route,
            route if route == Routes::AWAY as i32
                || route == Routes::BACK as i32
                || route == Routes::PAUSE as i32
                || route == Routes::RESUME as i32
        ) && let Some(room_key) = room_service.room_key_of(session_id)
        {
            self.append_current_snapshot(room_service, &room_key, dispatch);
        }
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        build_dominoes_settings()
    }

    fn game_id(&self) -> GameId {
        GameId::DOMINOES
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        match request.route {
            route if route == Routes::START as i32 => self.start(room_service, session_id),
            route if route == DominoesRoutes::PLAY_TILE as i32 => {
                self.play_tile(room_service, session_id, request.data)
            }
            route if route == DominoesRoutes::DRAW_TILE as i32 => {
                self.draw_tile(room_service, session_id)
            }
            route if route == DominoesRoutes::PASS as i32 => self.pass(room_service, session_id),
            route if route == DominoesRoutes::SELECT_STARTER as i32 => {
                self.select_starter(room_service, session_id, request.data)
            }
            _ => {
                room_service.error_response(session_id, request.route, WsResponseCode::NOT_IN_RANGE)
            }
        }
    }

    fn set_context(&mut self, senders: SessionSenders, room_service: Arc<AsyncMutex<RoomService>>) {
        self.senders = Some(senders);
        self.room_service = Some(room_service);
    }
}

pub(crate) fn round_start_bundle(state: &DominoesRoundState) -> RoundStartBundle {
    RoundStartBundle {
        event: WsDominoesRoundStartEvent {
            round: state.round,
            starter_position: state.current_position as i32,
            hand_size: state.hand_size() as i32,
            boneyard_count: state.boneyard.len() as i32,
            remaining_seconds: state.remaining_seconds as i32,
            turn_revision: state.turn_revision,
        },
        deals: state
            .positions
            .iter()
            .map(|position| {
                (
                    *position,
                    WsDominoesDealEvent {
                        position: *position as i32,
                        hand: state
                            .hands
                            .get(position)
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .map(Into::into)
                            .collect(),
                    },
                )
            })
            .collect(),
        snapshot: state.table_snapshot(),
        hands: state
            .positions
            .iter()
            .map(|position| (*position, state.hand_state(*position)))
            .collect(),
    }
}

pub(crate) fn append_round_start_bundle(
    room_service: &RoomService,
    room_key: &str,
    bundle: RoundStartBundle,
    dispatch: &mut Dispatch,
) {
    room_service.broadcast_connected(
        room_key,
        DominoesWsCode::ROUND_START as i32,
        bundle.event,
        dispatch,
    );
    for (position, deal) in bundle.deals {
        send_to_position(
            room_service,
            room_key,
            position,
            DominoesWsCode::DEAL as i32,
            deal,
            dispatch,
        );
    }
    append_snapshot_and_turn(room_service, room_key, &bundle.snapshot, dispatch);
    append_hand_states(room_service, room_key, bundle.hands, dispatch);
}

pub(crate) fn append_starter_selected(
    room_service: &RoomService,
    room_key: &str,
    result: StarterSelectionResult,
    source: DominoesActionSource,
    dispatch: &mut Dispatch,
) {
    room_service.broadcast_connected(
        room_key,
        DominoesWsCode::STARTER_SELECTED as i32,
        WsDominoesStarterSelectedEvent {
            position: result.position as i32,
            slot_index: result.slot_index as i32,
            tile: result.tile.into(),
            starter_position: result.starter_position.map(|position| position as i32),
            source,
        },
        dispatch,
    );
}

pub(crate) fn append_action_outcome(
    room_service: &RoomService,
    room_key: &str,
    outcome: ActionOutcome,
    dispatch: &mut Dispatch,
) {
    for event in outcome.events {
        match event {
            ActionEvent::Play {
                position,
                placement,
                score,
                total_score,
                source,
            } => room_service.broadcast_connected(
                room_key,
                DominoesWsCode::PLAY_TILE as i32,
                WsDominoesPlayEvent {
                    position: position as i32,
                    placement: placement.into(),
                    score,
                    total_score,
                    source,
                },
                dispatch,
            ),
            ActionEvent::Draw {
                position,
                boneyard_count,
                tile,
                playable,
                source,
            } => {
                room_service.broadcast_connected(
                    room_key,
                    DominoesWsCode::DRAW_TILE as i32,
                    WsDominoesDrawEvent {
                        position: position as i32,
                        boneyard_count: boneyard_count as i32,
                        source,
                    },
                    dispatch,
                );
                if let Some(tile) = tile {
                    send_to_position(
                        room_service,
                        room_key,
                        position,
                        DominoesWsCode::DRAWN_TILE as i32,
                        WsDominoesDrawnTileEvent {
                            tile: tile.into(),
                            playable,
                        },
                        dispatch,
                    );
                }
            }
            ActionEvent::Pass {
                position,
                consecutive_passes,
                source,
            } => room_service.broadcast_connected(
                room_key,
                DominoesWsCode::PASS as i32,
                WsDominoesPassEvent {
                    position: position as i32,
                    consecutive_passes: consecutive_passes as i32,
                    source,
                },
                dispatch,
            ),
        }
    }
    append_snapshot_and_turn(room_service, room_key, &outcome.snapshot, dispatch);
    append_hand_states(room_service, room_key, outcome.hands, dispatch);
    if let Some(result) = outcome.round_result {
        append_round_result(room_service, room_key, result, &outcome.snapshot, dispatch);
    }
}

pub(crate) fn append_snapshot_and_turn(
    room_service: &RoomService,
    room_key: &str,
    snapshot: &WsDominoesTableSnapshotEvent,
    dispatch: &mut Dispatch,
) {
    room_service.broadcast_connected(
        room_key,
        DominoesWsCode::TABLE_SNAPSHOT as i32,
        snapshot,
        dispatch,
    );
    if snapshot.phase == DominoesPhase::StarterSelection {
        if let Some(selection) = snapshot.starter_selection.clone() {
            room_service.broadcast_connected(
                room_key,
                DominoesWsCode::STARTER_SELECTION as i32,
                selection,
                dispatch,
            );
        }
    } else if snapshot.phase == DominoesPhase::Play {
        room_service.broadcast_connected(
            room_key,
            DominoesWsCode::TURN as i32,
            WsDominoesTurnEvent {
                position: snapshot.current_position,
                boneyard_count: snapshot.boneyard_count,
                remaining_seconds: snapshot.remaining_seconds,
                turn_revision: snapshot.turn_revision,
            },
            dispatch,
        );
    }
}

fn append_hand_states(
    room_service: &RoomService,
    room_key: &str,
    hands: Vec<(usize, WsDominoesHandState)>,
    dispatch: &mut Dispatch,
) {
    for (position, hand) in hands {
        send_to_position(
            room_service,
            room_key,
            position,
            DominoesWsCode::HAND_STATE as i32,
            hand,
            dispatch,
        );
    }
}

fn send_to_position<T: serde::Serialize>(
    room_service: &RoomService,
    room_key: &str,
    position: usize,
    code: i32,
    payload: T,
    dispatch: &mut Dispatch,
) {
    let data = serde_json::to_value(payload).unwrap_or_default();
    for recipient in room_service.connected_session_ids_for_position(room_key, position) {
        dispatch.messages.push(Delivery {
            recipient,
            payload: OutboundPayload::Event(share_type_public::CommonEvent {
                code,
                data: data.clone(),
            }),
        });
    }
}

fn append_round_result(
    room_service: &RoomService,
    room_key: &str,
    result: RoundResult,
    snapshot: &WsDominoesTableSnapshotEvent,
    dispatch: &mut Dispatch,
) {
    crate::official::settle_round(
        room_service,
        room_key,
        snapshot.round,
        snapshot.rule,
        &result,
    );
    room_service.broadcast_connected(
        room_key,
        DominoesWsCode::ROUND_OVER as i32,
        round_over_event(snapshot, &result),
        dispatch,
    );
    if result.game_over {
        room_service.finish_room_official_match(room_key);
        room_service.broadcast_connected(
            room_key,
            DominoesWsCode::GAME_OVER as i32,
            game_over_event(snapshot, &result),
            dispatch,
        );
    }
}

fn round_over_event(
    snapshot: &WsDominoesTableSnapshotEvent,
    result: &RoundResult,
) -> WsDominoesRoundOverEvent {
    WsDominoesRoundOverEvent {
        round: snapshot.round,
        winner_position: result.winner_position as i32,
        blocked: result.blocked,
        round_score: result.round_score,
        scores: result
            .scores
            .iter()
            .map(|(position, score)| (*position as i32, *score))
            .collect(),
        remaining_hands: result
            .remaining_hands
            .iter()
            .map(|(position, hand)| {
                (
                    *position as i32,
                    hand.iter().copied().map(Into::into).collect(),
                )
            })
            .collect(),
        remaining_seconds: snapshot.remaining_seconds,
    }
}

fn game_over_event(
    snapshot: &WsDominoesTableSnapshotEvent,
    result: &RoundResult,
) -> WsDominoesGameOverEvent {
    WsDominoesGameOverEvent {
        winner_positions: result
            .winner_positions
            .iter()
            .map(|position| *position as i32)
            .collect(),
        target_score: snapshot.target_score,
        scores: result
            .scores
            .iter()
            .map(|(position, score)| (*position as i32, *score))
            .collect(),
    }
}

fn map_error(error: CoreError) -> WsResponseCode {
    match error {
        CoreError::InvalidTile | CoreError::InvalidEndpoint | CoreError::TileDoesNotMatch => {
            WsResponseCode::ERROR_FORMAT
        }
        _ => WsResponseCode::NO_PERMISSION,
    }
}

#[cfg(test)]
#[path = "game/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "game/pruning_tests.rs"]
mod pruning_tests;

#[cfg(test)]
#[path = "game/rejected_common_tests.rs"]
mod rejected_common_tests;
