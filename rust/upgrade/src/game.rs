use std::{collections::HashMap, sync::Arc};

use serde_json::Value;
use share_type_public::{
    CommonEvent, GameId, Routes, UpgradeRoutes, UpgradeWsCode, WsCode, WsResponseCode,
    WsUpgradeBottomBuriedEvent, WsUpgradeBuryBottomRequest, WsUpgradeDeclareTrumpRequest,
    WsUpgradeHandEvent, WsUpgradePlayEvent, WsUpgradePlayRequest, WsUpgradeSelectTrumpRequest,
    WsUpgradeTableSnapshotEvent,
};
use tokio::sync::Mutex;
use ws_common::GameState;
use ws_common::{
    ClientRequest, Delivery, Dispatch, GameHandler, OutboundPayload, RequestResponse, RoomService,
    SessionId, SessionSenders,
};

use crate::{
    game_setting::{
        KEY_ATTACKING_WIN_SCORE, KEY_DECK_COUNT, KEY_PLAY_TIME, KEY_REMOVED_RANK_COUNT,
        KEY_SCORE_PER_LEVEL, KEY_SHUTOUT_BONUS_LEVELS, build_upgrade_settings,
        deck_count_from_setting,
    },
    state::{PLAYER_COUNT, UpgradeGameState, UpgradeRules, UpgradeStateHandle, first_upgrade_rank},
};

pub(crate) type StateRegistry = Arc<std::sync::Mutex<HashMap<String, UpgradeStateHandle>>>;

pub struct UpgradeGameHandler {
    room_service: Option<Arc<Mutex<RoomService>>>,
    senders: Option<SessionSenders>,
    states: StateRegistry,
}

struct UpgradeGameStateHandle {
    inner: UpgradeStateHandle,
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

impl UpgradeGameHandler {
    fn play_time(configs: &HashMap<String, i32>) -> u32 {
        configs.get(KEY_PLAY_TIME).copied().unwrap_or(30).max(1) as u32
    }

    fn configs_to_rules(configs: &HashMap<String, i32>) -> UpgradeRules {
        let deck_count = deck_count_from_setting(configs.get(KEY_DECK_COUNT).copied().unwrap_or(0));
        let removed_rank_count = configs
            .get(KEY_REMOVED_RANK_COUNT)
            .copied()
            .unwrap_or(0)
            .clamp(0, 6) as usize;
        let total_cards = usize::from(deck_count.get()) * 54;
        let bottom_card_count = if total_cards.is_multiple_of(4) { 8 } else { 10 };
        UpgradeRules {
            deck_count,
            target_rank: first_upgrade_rank(removed_rank_count, upgrade_common::Rank::Ace),
            final_target_rank: upgrade_common::Rank::Ace,
            removed_rank_count,
            attacking_win_score: configs
                .get(KEY_ATTACKING_WIN_SCORE)
                .copied()
                .unwrap_or(80)
                .max(1),
            score_per_level: configs
                .get(KEY_SCORE_PER_LEVEL)
                .copied()
                .unwrap_or(40)
                .max(1),
            shutout_bonus_levels: configs
                .get(KEY_SHUTOUT_BONUS_LEVELS)
                .copied()
                .unwrap_or(1)
                .clamp(0, 3) as u8,
            bottom_card_count,
            trump_suit: None,
        }
    }

    fn state(&self, room_key: &str) -> Option<UpgradeStateHandle> {
        self.states.lock().unwrap().get(room_key).cloned()
    }

    fn current_state(
        &self,
        room_service: &RoomService,
        room_key: &str,
    ) -> Option<UpgradeStateHandle> {
        let state = self.state(room_key)?;
        let room_common = room_service.room_common_state(room_key)?;
        let guard = state.lock();
        // 旧实例只读身份；其锁中毒不能影响同名新房间。
        let state_common = match &guard {
            Ok(state) => &state.base,
            Err(error) => &error.get_ref().base,
        };
        if !Arc::ptr_eq(state_common, &room_common) {
            return None;
        }
        let guard = guard.unwrap();
        let running = !guard.base.lock().unwrap().stop_requested();
        drop(guard);
        running.then_some(state)
    }

    /// Manual requests must not race automatic control or a disconnected seat.
    /// BACK restores an away human; a disconnected human must rejoin.
    fn human_action_allowed(state: &UpgradeStateHandle, position: usize) -> bool {
        let state = state.lock().unwrap();
        let base = state.base.lock().unwrap();
        !base.is_away(position)
            && !base.is_disconnected(position)
            && !base.is_ai_position(position)
            && !base.is_ai_takeover_position(position)
    }

    fn push_private_event<T: serde::Serialize>(
        dispatch: &mut Dispatch,
        recipient: SessionId,
        code: UpgradeWsCode,
        payload: T,
    ) {
        dispatch.messages.push(Delivery {
            recipient,
            payload: OutboundPayload::Event(CommonEvent {
                code: code as i32,
                data: serde_json::to_value(payload).unwrap_or(Value::Null),
            }),
        });
    }

    fn push_private_hand(
        &self,
        dispatch: &mut Dispatch,
        room_service: &RoomService,
        session_id: SessionId,
        state: &UpgradeStateHandle,
    ) {
        let Some(position) = room_service.session_position(session_id) else {
            return;
        };
        let state_guard = state.lock().unwrap();
        let hand = state_guard.private_hand(position);
        let round_index = state_guard.round_index;
        Self::push_private_event(
            dispatch,
            session_id,
            UpgradeWsCode::HAND_UPDATED,
            WsUpgradeHandEvent {
                position: position as i32,
                cards: hand,
                round_index: Some(round_index),
            },
        );
    }

    fn push_snapshot(
        &self,
        dispatch: &mut Dispatch,
        room_service: &RoomService,
        room_key: &str,
        state: &UpgradeStateHandle,
    ) {
        let snapshot: WsUpgradeTableSnapshotEvent = state.lock().unwrap().snapshot();
        room_service.broadcast(room_key, WsCode::TABLE_SNAPSHOT as i32, snapshot, dispatch);
    }

    fn handle_start(&self, room_service: &mut RoomService, session_id: SessionId) -> Dispatch {
        let route = Routes::START as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        if position != 0 {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let mut dispatch = Dispatch::default();
        if !room_service.require_room_membership(session_id, route, &mut dispatch) {
            return dispatch;
        }
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        #[cfg(feature = "official")]
        if room_service.room_position_has_membership_record(&room_key, position)
            && !room_service.room_position_has_active_membership(&room_key, position)
        {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        if !room_service.room_is_ready_to_start(&room_key) {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        }
        if let Some(state) = self.current_state(room_service, &room_key) {
            let can_advance =
                state.lock().unwrap().phase == share_type_public::UpgradePhase::Settlement;
            if !can_advance {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let advanced = state.lock().unwrap().advance_after_settlement();
            if !matches!(advanced, Ok(true)) {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            state.lock().unwrap().set_turn_countdown(0);
            room_service.broadcast(
                &room_key,
                WsCode::START as i32,
                serde_json::json!({}),
                &mut dispatch,
            );
            self.push_snapshot(&mut dispatch, room_service, &room_key, &state);
            room_service.push_ok_response(&mut dispatch, session_id, route);
            return dispatch;
        }
        let Some(common) = room_service.reset_room_common_state_for_new_game(&room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        let configs = room_service.room_configs(&room_key).unwrap_or_default();
        let rules = Self::configs_to_rules(&configs);
        let mut game_state = UpgradeGameState::from_common(Arc::clone(&common));
        if game_state.deal_new_round(rules).is_err() {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_IN_RANGE);
        }
        game_state.set_turn_countdown(0);
        let state = Arc::new(std::sync::Mutex::new(game_state));
        room_service.set_room_game_state(
            &room_key,
            Box::new(UpgradeGameStateHandle {
                inner: Arc::clone(&state),
            }),
        );
        self.states
            .lock()
            .unwrap()
            .insert(room_key.clone(), Arc::clone(&state));
        #[cfg(feature = "official")]
        crate::official::create_match(room_service, &room_key);
        if let (Some(room_service_arc), Some(senders_arc)) =
            (self.room_service.as_ref(), self.senders.as_ref())
        {
            crate::game_loop::start_upgrade_game_loop(
                room_key.clone(),
                Arc::clone(&state),
                Arc::clone(room_service_arc),
                Arc::clone(senders_arc),
                Arc::clone(&self.states),
                room_service
                    .game_loop_guard(&room_key)
                    .expect("active game loop"),
            );
        }

        room_service.broadcast(
            &room_key,
            WsCode::START as i32,
            serde_json::json!({}),
            &mut dispatch,
        );
        self.push_snapshot(&mut dispatch, room_service, &room_key, &state);
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn handle_bury_bottom(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: Value,
    ) -> Dispatch {
        let route = UpgradeRoutes::BURY_BOTTOM as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Ok(request) = RoomService::parse_payload::<WsUpgradeBuryBottomRequest>(data) else {
            return room_service.error_response(session_id, route, WsResponseCode::ERROR_FORMAT);
        };
        let Some(state) = self.current_state(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        if !Self::human_action_allowed(&state, position) {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let play_time = Self::play_time(&room_service.room_configs(&room_key).unwrap_or_default());
        let result = {
            let mut state_guard = state.lock().unwrap();
            if state_guard.base.lock().unwrap().turn_countdown == 0 {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let result = state_guard.bury_bottom(position, request.cards);
            if result.is_ok() && state_guard.phase == share_type_public::UpgradePhase::Play {
                state_guard.set_turn_countdown(play_time);
            }
            result
        };
        if result.is_err() {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let state_guard = state.lock().unwrap();
        let event = WsUpgradeBottomBuriedEvent {
            position: position as i32,
            name: state_guard.player_name(position),
            bottom_card_count: state_guard.rules.bottom_card_count as i32,
        };
        let snapshot = state_guard.snapshot();
        let hand = state_guard.private_hand(position);
        let round_index = state_guard.round_index;
        drop(state_guard);
        let mut dispatch = Dispatch::default();
        room_service.broadcast(
            &room_key,
            UpgradeWsCode::BOTTOM_BURIED as i32,
            event,
            &mut dispatch,
        );
        Self::push_private_event(
            &mut dispatch,
            session_id,
            UpgradeWsCode::HAND_UPDATED,
            WsUpgradeHandEvent {
                position: position as i32,
                cards: hand,
                round_index: Some(round_index),
            },
        );
        room_service.broadcast(
            &room_key,
            WsCode::TABLE_SNAPSHOT as i32,
            snapshot,
            &mut dispatch,
        );
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn handle_select_trump(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: Value,
    ) -> Dispatch {
        let route = UpgradeRoutes::SELECT_TRUMP as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Ok(request) = RoomService::parse_payload::<WsUpgradeSelectTrumpRequest>(data) else {
            return room_service.error_response(session_id, route, WsResponseCode::ERROR_FORMAT);
        };
        let Some(state) = self.current_state(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        if !Self::human_action_allowed(&state, position) {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let result = {
            let mut state_guard = state.lock().unwrap();
            if state_guard.base.lock().unwrap().turn_countdown == 0 {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            state_guard.select_trump(position, request.trump_suit)
        };
        if result.is_err() {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let snapshot = state.lock().unwrap().snapshot();
        let mut dispatch = Dispatch::default();
        room_service.broadcast(
            &room_key,
            WsCode::TABLE_SNAPSHOT as i32,
            snapshot,
            &mut dispatch,
        );
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn handle_declare_trump(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: Value,
    ) -> Dispatch {
        let route = UpgradeRoutes::DECLARE_TRUMP as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Ok(request) = RoomService::parse_payload::<WsUpgradeDeclareTrumpRequest>(data) else {
            return room_service.error_response(session_id, route, WsResponseCode::ERROR_FORMAT);
        };
        let Some(state) = self.current_state(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        if !Self::human_action_allowed(&state, position) {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let declaration = match state.lock().unwrap().declare_trump(position, request.cards) {
            Ok(declaration) => declaration,
            Err(_) => {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
        };
        let mut dispatch = Dispatch::default();
        room_service.broadcast(
            &room_key,
            UpgradeWsCode::TRUMP_DECLARED as i32,
            declaration,
            &mut dispatch,
        );
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }

    fn handle_play(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: Value,
    ) -> Dispatch {
        let route = Routes::PLAY as i32;
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(session_id, route, WsResponseCode::NOT_LOGIN);
        };
        let Ok(request) = RoomService::parse_payload::<WsUpgradePlayRequest>(data) else {
            return room_service.error_response(session_id, route, WsResponseCode::ERROR_FORMAT);
        };
        let Some(state) = self.current_state(room_service, &room_key) else {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        };
        if !Self::human_action_allowed(&state, position) {
            return room_service.error_response(session_id, route, WsResponseCode::NO_PERMISSION);
        }
        let play_time = Self::play_time(&room_service.room_configs(&room_key).unwrap_or_default());
        let (resolution, event, snapshot, settlement) = {
            let mut state_guard = state.lock().unwrap();
            if state_guard.base.lock().unwrap().turn_countdown == 0 {
                return room_service.error_response(
                    session_id,
                    route,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let resolution = match state_guard.play_cards(position, request.cards) {
                Ok(resolution) => resolution,
                Err(_) => {
                    return room_service.error_response(
                        session_id,
                        route,
                        WsResponseCode::NO_PERMISSION,
                    );
                }
            };
            if !resolution.finished {
                state_guard.set_turn_countdown(play_time);
            }
            let event = WsUpgradePlayEvent {
                position: position as i32,
                name: state_guard.player_name(position),
                cards: resolution.played_cards.clone(),
                trick_index: state_guard.trick_index,
                next_position: state_guard.current_position as i32,
                remaining_hand_count: state_guard.private_hand(position).len() as i32,
                failed_throw: resolution.failed_throw.clone(),
            };
            let snapshot = state_guard.snapshot();
            let settlement = resolution.finished.then(|| state_guard.settlement_event());
            (resolution, event, snapshot, settlement)
        };
        let mut dispatch = Dispatch::default();
        room_service.broadcast(&room_key, WsCode::PLAY as i32, event, &mut dispatch);
        room_service.broadcast(
            &room_key,
            WsCode::TABLE_SNAPSHOT as i32,
            snapshot,
            &mut dispatch,
        );
        if let Some(settlement) = settlement {
            room_service.broadcast(
                &room_key,
                WsCode::GAME_OVER as i32,
                settlement,
                &mut dispatch,
            );
        }
        // Marking a move as accepted belongs to the state transition, while
        // this response confirms only the caller's own request.
        let _ = resolution;
        room_service.push_ok_response(&mut dispatch, session_id, route);
        dispatch
    }
}

impl Default for UpgradeGameHandler {
    fn default() -> Self {
        Self {
            room_service: None,
            senders: None,
            states: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }
}

impl GameHandler for UpgradeGameHandler {
    #[cfg(feature = "official")]
    fn authorize_join(
        &self,
        join: &share_type_public::WsJoinRequest,
    ) -> ws_common::JoinAuthorizationFuture {
        Box::pin(crate::official::authorize_join(join.session_id.clone()))
    }

    fn supports_ai_players(&self) -> bool {
        cfg!(feature = "official")
    }

    fn after_common_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        if request.route != Routes::JOIN as i32 || !join_succeeded(dispatch, session_id) {
            return;
        }
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return;
        };
        let Some(position) = room_service.session_position(session_id) else {
            return;
        };
        let Some(state) = self.current_state(room_service, &room_key) else {
            let configs = room_service.room_configs(&room_key).unwrap_or_default();
            let Some(common) = room_service.room_common_state(&room_key) else {
                return;
            };
            let mut lobby = UpgradeGameState::from_common(common);
            lobby.rules = Self::configs_to_rules(&configs);
            lobby.hands = (0..PLAYER_COUNT)
                .map(|position| (position, Vec::new()))
                .collect();
            Self::push_private_event(
                dispatch,
                session_id,
                UpgradeWsCode::HAND_UPDATED,
                WsUpgradeHandEvent {
                    position: position as i32,
                    cards: Vec::new(),
                    round_index: None,
                },
            );
            dispatch.messages.push(Delivery {
                recipient: session_id,
                payload: OutboundPayload::Event(CommonEvent {
                    code: WsCode::TABLE_SNAPSHOT as i32,
                    data: serde_json::to_value(lobby.snapshot()).unwrap_or(Value::Null),
                }),
            });
            return;
        };
        let settlement = {
            let state = state.lock().unwrap();
            (state.phase == share_type_public::UpgradePhase::Settlement)
                .then(|| state.settlement_event())
        };
        self.push_private_hand(dispatch, room_service, session_id, &state);
        self.push_snapshot(dispatch, room_service, &room_key, &state);
        if let Some(settlement) = settlement {
            dispatch.messages.push(Delivery {
                recipient: session_id,
                payload: OutboundPayload::Event(CommonEvent {
                    code: WsCode::GAME_OVER as i32,
                    data: serde_json::to_value(settlement).unwrap_or(Value::Null),
                }),
            });
        }
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(ws_common::SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        build_upgrade_settings()
    }

    fn game_id(&self) -> GameId {
        GameId::UPGRADE
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        match request.route {
            route if route == Routes::START as i32 => self.handle_start(room_service, session_id),
            route if route == Routes::PLAY as i32 => {
                self.handle_play(room_service, session_id, request.data)
            }
            route if route == UpgradeRoutes::BURY_BOTTOM as i32 => {
                self.handle_bury_bottom(room_service, session_id, request.data)
            }
            route if route == UpgradeRoutes::SELECT_TRUMP as i32 => {
                self.handle_select_trump(room_service, session_id, request.data)
            }
            route if route == UpgradeRoutes::DECLARE_TRUMP as i32 => {
                self.handle_declare_trump(room_service, session_id, request.data)
            }
            _ => {
                room_service.error_response(session_id, request.route, WsResponseCode::NOT_IN_RANGE)
            }
        }
    }

    fn set_context(&mut self, senders: SessionSenders, room_service: Arc<Mutex<RoomService>>) {
        self.senders = Some(senders);
        self.room_service = Some(room_service);
    }
}

impl ws_common::GameState for UpgradeGameStateHandle {
    fn can_accept_players(&self) -> bool {
        self.inner.lock().unwrap().phase == share_type_public::UpgradePhase::Start
    }

    fn shared_common_state(&self) -> Arc<std::sync::Mutex<ws_common::CommonGameState>> {
        Arc::clone(&self.inner.lock().unwrap().base)
    }
}

#[cfg(test)]
#[path = "game/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "game/coverage_tests.rs"]
mod coverage_tests;

#[cfg(test)]
#[path = "game/manual_control_tests.rs"]
mod manual_control_tests;

#[cfg(test)]
#[path = "game/state_identity_tests.rs"]
mod state_identity_tests;
