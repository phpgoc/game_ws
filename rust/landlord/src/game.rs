use std::collections::HashMap;
use std::sync::Arc;

use share_type_public::games::landlord::{
    WsCallLandlordEvent, WsCallLandlordRequest, WsPlayEvent, WsPlayRequest,
};
use share_type_public::{GameId, LandlordRoutes, Routes, WsCode, WsReJoinResponse, WsResponseCode};
use tokio::sync::Mutex;
use ws_common::{
    ClientRequest, Dispatch, GameHandler, OutboundPayload, RequestResponse, RoomService, SessionId,
    SessionSenders, SharedGameState,
};

use crate::game_loop::start_game_loop;
use crate::game_setting::build_landlord_settings;
use crate::game_state::{LandlordGameState, LandlordLoopState};
use share_type_public::LandlordPhase;

use crate::play_validator::validate_play_request;

pub struct LandlordGameHandler {
    room_service: Option<Arc<Mutex<RoomService>>>,
    senders: Option<SessionSenders>,
    loop_states: LoopStateRegistry,
}

type LoopStateHandle = Arc<std::sync::Mutex<LandlordLoopState>>;
type LoopStateRegistry = Arc<std::sync::Mutex<HashMap<String, LoopStateHandle>>>;

#[cfg(test)]
#[path = "game/pruning_tests.rs"]
mod pruning_tests;

#[cfg(test)]
#[path = "game/manual_control_tests.rs"]
mod manual_control_tests;

fn loop_state_matches_common(
    loop_state: &LoopStateHandle,
    common: &Arc<std::sync::Mutex<ws_common::CommonGameState>>,
) -> bool {
    let state = loop_state.lock();
    let state_common = match &state {
        Ok(state) => &state.base,
        Err(error) => &error.get_ref().base,
    };
    if !Arc::ptr_eq(state_common, common) {
        return false;
    }
    // An identity match must still reject the current poisoned instance.
    let state = state.unwrap();
    drop(state.base.lock().unwrap());
    true
}

fn running_loop_state_matches_common(
    loop_state: &LoopStateHandle,
    common: &Arc<std::sync::Mutex<ws_common::CommonGameState>>,
) -> bool {
    if !loop_state_matches_common(loop_state, common) {
        return false;
    }
    !loop_state.lock().unwrap().stop_requested()
}

fn join_succeeded(dispatch: &Dispatch, session_id: SessionId) -> bool {
    dispatch.messages.iter().any(|message| {
        if message.recipient != session_id {
            return false;
        }
        matches!(
            &message.payload,
            OutboundPayload::Response(RequestResponse::WithData(response))
                if response.route == Routes::JOIN as i32
                    && response.code as i32 == WsResponseCode::JOINED as i32
        )
    })
}

/// Pure check shared between game handler and play_validator
fn validate_play_request_inner(s: &LandlordLoopState, position: usize, cards: &[i32]) -> bool {
    if s.phase != LandlordPhase::Play || s.current_position != position {
        return false;
    }
    validate_play_request(s, position, cards)
}

fn human_action_allowed(state: &LandlordLoopState, position: usize) -> bool {
    let base = state.base.lock().unwrap();
    base.turn_countdown > 0
        && !base.is_away(position)
        && !base.is_disconnected(position)
        && !base.is_ai_position(position)
        && !base.is_ai_takeover_position(position)
}

// ─── START ────────────────────────────────────────────────────────────
impl LandlordGameHandler {
    fn handle_start(&mut self, room_service: &mut RoomService, session_id: SessionId) -> Dispatch {
        self.prune_stopped_loop_states();

        // Only the creator (position 0) may start
        let Some(position) = room_service.session_position(session_id) else {
            return room_service.error_response(
                session_id,
                Routes::START as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        if position != 0 {
            return room_service.error_response(
                session_id,
                Routes::START as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }

        let mut dispatch = Dispatch::default();
        if !room_service.require_room_membership(session_id, Routes::START as i32, &mut dispatch) {
            return dispatch;
        }
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(
                session_id,
                Routes::START as i32,
                WsResponseCode::NOT_IN_RANGE,
            );
        };
        if !room_service.room_is_ready_to_start(&room_key) {
            return room_service.error_response(
                session_id,
                Routes::START as i32,
                WsResponseCode::NOT_IN_RANGE,
            );
        }
        if cfg!(feature = "official")
            && room_service.room_position_has_membership_record(&room_key, 0)
            && !room_service.room_position_has_active_membership(&room_key, 0)
        {
            return room_service.error_response(
                session_id,
                Routes::START as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }

        let Some(mut shared_common_state) = room_service.room_common_state(&room_key) else {
            return room_service.error_response(
                session_id,
                Routes::START as i32,
                WsResponseCode::NO_PERMISSION,
            );
        };
        let stop_requested = shared_common_state.lock().unwrap().stop_requested();
        if stop_requested {
            let Some(next_common_state) =
                room_service.reset_room_common_state_for_new_game(&room_key)
            else {
                return room_service.error_response(
                    session_id,
                    Routes::START as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            };
            shared_common_state = next_common_state;
        }

        // Prevent re-starting if the current room loop is already running.
        // If an old room with the same key left a stale loop_state, remove it.
        if let Some(existing) = self.loop_state(&room_key) {
            if loop_state_matches_common(&existing, &shared_common_state) {
                return room_service.error_response(
                    session_id,
                    Routes::START as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            self.remove_loop_state_if_same(&room_key, &existing);
        }
        let loop_state = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(Arc::clone(
            &shared_common_state,
        ))));

        room_service.set_room_game_state(
            &room_key,
            Box::new(LandlordGameState::from_loop_state(Arc::clone(&loop_state))),
        );
        self.loop_states
            .lock()
            .unwrap()
            .insert(room_key.clone(), Arc::clone(&loop_state));

        crate::official::create_match(room_service, &room_key);
        if let (Some(room_service_arc), Some(senders_arc)) =
            (self.room_service.as_ref(), self.senders.as_ref())
        {
            start_game_loop(
                room_key.clone(),
                loop_state,
                Arc::clone(room_service_arc),
                Arc::clone(senders_arc),
                Arc::clone(&self.loop_states),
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
        room_service.push_ok_response(&mut dispatch, session_id, Routes::START as i32);
        dispatch
    }

    fn loop_state(&self, room_key: &str) -> Option<LoopStateHandle> {
        self.loop_states.lock().unwrap().get(room_key).cloned()
    }

    /// Resolve a loop only when it belongs to the room entry that currently
    /// owns this key. A just-removed room may leave its async loop in the
    /// registry briefly while a new room with the same name is already live.
    fn current_loop_state(
        &self,
        room_service: &RoomService,
        room_key: &str,
    ) -> Option<LoopStateHandle> {
        let loop_state = self.loop_state(room_key)?;
        let Some(common) = room_service.room_common_state(room_key) else {
            self.remove_loop_state_if_same(room_key, &loop_state);
            return None;
        };
        if running_loop_state_matches_common(&loop_state, &common) {
            Some(loop_state)
        } else {
            self.remove_loop_state_if_same(room_key, &loop_state);
            None
        }
    }

    fn remove_loop_state_if_same(&self, room_key: &str, expected: &LoopStateHandle) {
        let mut states = self.loop_states.lock().unwrap();
        if states
            .get(room_key)
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            states.remove(room_key);
        }
    }

    fn prune_stopped_loop_states(&self) {
        let states = self
            .loop_states
            .lock()
            .unwrap()
            .iter()
            .map(|(key, state)| (key.clone(), Arc::clone(state)))
            .collect::<Vec<_>>();
        for (room_key, state) in states {
            // 这里只决定索引是否保留，不恢复损坏的游戏状态。不能让单房间的
            // 中毒锁经 unwrap 扩散到整个索引，否则其他房间也无法再开局。
            let common = state.lock().ok().map(|state| Arc::clone(&state.base));
            let Some(common) = common else {
                ws_common::tracing::error!(
                    room_key,
                    "discarding poisoned landlord loop from registry"
                );
                self.remove_loop_state_if_same(&room_key, &state);
                continue;
            };
            let keep = match common.lock() {
                Ok(common) => !common.stop_requested(),
                Err(_) => {
                    ws_common::tracing::error!(
                        room_key,
                        "discarding landlord loop with poisoned common state"
                    );
                    false
                }
            };
            if !keep {
                self.remove_loop_state_if_same(&room_key, &state);
            }
        }
    }
}

// ─── CALL_LANDLORD ────────────────────────────────────────────────────
impl LandlordGameHandler {
    fn handle_call_landlord(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: serde_json::Value,
    ) -> Dispatch {
        let Some(pos) = room_service.session_position(session_id) else {
            return room_service.error_response(
                session_id,
                LandlordRoutes::CALL_LANDLORD as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(
                session_id,
                LandlordRoutes::CALL_LANDLORD as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };

        let Ok(payload) = RoomService::parse_payload::<WsCallLandlordRequest>(data) else {
            return room_service.error_response(
                session_id,
                LandlordRoutes::CALL_LANDLORD as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };

        let score: u8 = payload.score;

        let Some(loop_state) = self.current_loop_state(room_service, &room_key) else {
            return room_service.error_response(
                session_id,
                LandlordRoutes::CALL_LANDLORD as i32,
                WsResponseCode::NO_PERMISSION,
            );
        };

        let name;
        {
            let mut s = loop_state.lock().unwrap();
            if s.phase != LandlordPhase::CallLandlord
                || s.action_received()
                || !human_action_allowed(&s, pos)
            {
                return room_service.error_response(
                    session_id,
                    LandlordRoutes::CALL_LANDLORD as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            if s.current_position != pos {
                return room_service.error_response(
                    session_id,
                    LandlordRoutes::CALL_LANDLORD as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            if score > 3 {
                return room_service.error_response(
                    session_id,
                    LandlordRoutes::CALL_LANDLORD as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            if score > 0 && score <= s.score as u8 {
                return room_service.error_response(
                    session_id,
                    LandlordRoutes::CALL_LANDLORD as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }

            // 0 = 不叫，>0 = 叫分
            if score > 0 {
                s.score = score as u32;
            }
            // Record the call in history for game loop's landlord determination
            s.call_history.push((pos, score));
            // 本轮叫分/不叫已收到
            s.set_action_received(true);
            name = s.player_name(pos);
        }

        // 广播叫分事件给所有人（含自己，方便前端统一处理）
        let mut dispatch = Dispatch::default();
        room_service.broadcast_connected(
            &room_key,
            WsCode::CALL_LANDLORD as i32,
            WsCallLandlordEvent { name, score },
            &mut dispatch,
        );
        room_service.push_ok_response(
            &mut dispatch,
            session_id,
            LandlordRoutes::CALL_LANDLORD as i32,
        );
        dispatch
    }
}

// ─── PLAY ─────────────────────────────────────────────────────────────
impl LandlordGameHandler {
    fn handle_play(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: serde_json::Value,
    ) -> Dispatch {
        let Some(pos) = room_service.session_position(session_id) else {
            return room_service.error_response(
                session_id,
                Routes::PLAY as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return room_service.error_response(
                session_id,
                Routes::PLAY as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };

        let Ok(payload) = RoomService::parse_payload::<WsPlayRequest>(data) else {
            return room_service.error_response(
                session_id,
                Routes::PLAY as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        let cards = payload.cards;

        let Some(loop_state) = self.current_loop_state(room_service, &room_key) else {
            return room_service.error_response(
                session_id,
                Routes::PLAY as i32,
                WsResponseCode::NO_PERMISSION,
            );
        };

        let name;
        {
            let mut s = loop_state.lock().unwrap();
            if s.action_received()
                || !human_action_allowed(&s, pos)
                || !validate_play_request_inner(&s, pos, &cards)
            {
                return room_service.error_response(
                    session_id,
                    Routes::PLAY as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }

            // Record the play in the loop state
            s.current_play = cards.clone();
            s.set_action_received(true);
            name = s.player_name(pos);
        }

        let mut dispatch = Dispatch::default();
        room_service.broadcast_connected(
            &room_key,
            WsCode::PLAY as i32,
            WsPlayEvent { name, cards },
            &mut dispatch,
        );
        room_service.push_ok_response(&mut dispatch, session_id, Routes::PLAY as i32);
        dispatch
    }
}

// Cleanup hook for game loop to remove loop_state when a room ends
impl LandlordGameHandler {
    pub fn remove_loop_state(&mut self, room_key: &str) {
        self.loop_states.lock().unwrap().remove(room_key);
    }
}

impl Default for LandlordGameHandler {
    fn default() -> Self {
        Self {
            room_service: None,
            senders: None,
            loop_states: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }
}

impl GameHandler for LandlordGameHandler {
    fn supports_ai_players(&self) -> bool {
        cfg!(feature = "official")
    }

    #[cfg(feature = "official")]
    fn authorize_join(
        &self,
        join: &share_type_public::WsJoinRequest,
    ) -> ws_common::JoinAuthorizationFuture {
        Box::pin(crate::official::authorize_join(join.session_id.clone()))
    }

    fn after_common_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        if request.route == Routes::AWAY as i32 {
            let Some(room_key) = room_service.room_key_of(session_id) else {
                return;
            };
            let Some(position) = room_service.session_position(session_id) else {
                return;
            };
            let Some(loop_state) = self.current_loop_state(room_service, &room_key) else {
                return;
            };
            let away_time = room_service
                .room_configs(&room_key)
                .and_then(|configs| configs.get("away_time").copied())
                .unwrap_or(5)
                .max(0) as u32;
            let state = loop_state.lock().unwrap();
            if state.current_position == position
                && state.is_away(position)
                && !state.action_received()
                && matches!(
                    state.phase,
                    LandlordPhase::CallLandlord | LandlordPhase::Play
                )
                && state.turn_countdown() > away_time
            {
                state.set_turn_countdown(away_time);
            }
            return;
        }
        if request.route != Routes::JOIN as i32 || !join_succeeded(dispatch, session_id) {
            if matches!(request.route, r if r == Routes::QUIT as i32 || r == Routes::DISBAND as i32)
            {
                self.prune_stopped_loop_states();
            }
            return;
        }

        let Some(room_key) = room_service.room_key_of(session_id) else {
            return;
        };
        let Some(loop_state) = self.current_loop_state(room_service, &room_key) else {
            return;
        };

        let current_position = room_service.session_position(session_id);
        let rejoin_data = {
            let state = loop_state.lock().unwrap();
            if !matches!(
                state.phase,
                LandlordPhase::CallLandlord | LandlordPhase::Play
            ) {
                None
            } else {
                let my_cards = current_position
                    .and_then(|position| state.hands.get(&position).cloned())
                    .unwrap_or_default();
                let other_cards_numbers = state
                    .hands
                    .iter()
                    .filter(|(position, _)| Some(**position) != current_position)
                    .map(|(position, cards)| (*position as i32, cards.len() as i32))
                    .collect();
                let player_scores = state
                    .player_scores
                    .iter()
                    .map(|(position, score)| (*position as i32, *score))
                    .collect();
                Some(WsReJoinResponse {
                    other_cards_numbers,
                    player_scores,
                    my_cards,
                    now_playing: state.current_position as i32,
                    phase: state.phase as i32,
                    landlord_position: state.landlord_position.map(|position| position as i32),
                    score: state.score,
                    hidden_cards: if state.phase == LandlordPhase::Play {
                        state.hidden_cards.clone()
                    } else {
                        Vec::new()
                    },
                    last_play_position: if state.last_play.is_empty() {
                        None
                    } else {
                        Some(state.last_play_position as i32)
                    },
                    last_play: state.last_play.clone(),
                    dominoes: None,
                })
            }
        };

        for message in dispatch.messages.iter_mut() {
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
                    serde_json::to_value(&rejoin_data).unwrap_or(serde_json::Value::Null);
            }
        }
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        build_landlord_settings()
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        match request.route {
            r if r == Routes::START as i32 => self.handle_start(room_service, session_id),

            r if r == LandlordRoutes::CALL_LANDLORD as i32 => {
                self.handle_call_landlord(room_service, session_id, request.data)
            }

            r if r == Routes::PLAY as i32 => {
                self.handle_play(room_service, session_id, request.data)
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

#[cfg(test)]
#[path = "game/coverage_tests.rs"]
mod coverage_tests;

#[cfg(test)]
#[path = "game/duplicate_request_tests.rs"]
mod duplicate_request_tests;

#[cfg(test)]
#[path = "game/duplicate_ws_tests.rs"]
mod duplicate_ws_tests;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use ws_common::CommonGameState;

    use super::*;

    #[test]
    fn loop_state_identity_requires_the_exact_room_common_arc() {
        let current_common = Arc::new(Mutex::new(CommonGameState::new()));
        let same_common = Arc::clone(&current_common);
        let replacement_common = Arc::new(Mutex::new(CommonGameState::new()));
        let loop_state = Arc::new(Mutex::new(LandlordLoopState::new(current_common)));

        assert!(loop_state_matches_common(&loop_state, &same_common));
        assert!(!loop_state_matches_common(&loop_state, &replacement_common));

        loop_state.lock().unwrap().request_stop();
        assert!(!running_loop_state_matches_common(
            &loop_state,
            &same_common
        ));
    }

    fn playable_request_state() -> (
        RoomService,
        LandlordGameHandler,
        Arc<Mutex<LandlordLoopState>>,
    ) {
        let mut room_service = RoomService::default();
        let room_key = "landlord-play-request-room";
        for session_id in 1..=3 {
            room_service.connect(session_id);
            room_service
                .handle_common_request(
                    session_id,
                    &ClientRequest {
                        route: Routes::JOIN as i32,
                        data: serde_json::json!({
                            "name": format!("P{}", session_id - 1),
                            "password": room_key,
                            "game_id": GameId::LANDLORD as i32,
                        }),
                    },
                    GameId::LANDLORD,
                    build_landlord_settings,
                )
                .expect("join should be handled");
        }

        let common = room_service
            .room_common_state(room_key)
            .expect("room common state");
        let mut state = LandlordLoopState::new(common);
        state.phase = LandlordPhase::Play;
        state.set_turn_countdown(11);
        state.landlord_position = Some(0);
        state.current_position = 1;
        state.last_play_position = 0;
        state.last_play = vec![2];
        state.hands = HashMap::from([(0, vec![2]), (1, vec![3]), (2, vec![4])]);
        let state = Arc::new(Mutex::new(state));

        let handler = LandlordGameHandler::default();
        handler
            .loop_states
            .lock()
            .unwrap()
            .insert(room_key.to_owned(), Arc::clone(&state));
        (room_service, handler, state)
    }

    fn has_response(dispatch: &Dispatch, route: Routes, code: WsResponseCode) -> bool {
        dispatch.messages.iter().any(|message| {
            matches!(
                &message.payload,
                OutboundPayload::Response(RequestResponse::WithoutData(response))
                    if response.route == route as i32 && response.code as i32 == code as i32
            )
        })
    }

    #[test]
    fn malformed_play_cards_are_not_silently_accepted_as_a_pass() {
        let (mut room_service, handler, state) = playable_request_state();

        for data in [
            serde_json::json!({}),
            serde_json::json!({ "cards": "invalid" }),
            serde_json::json!({ "cards": [3, "invalid"] }),
        ] {
            let dispatch = handler.handle_play(&mut room_service, 2, data);

            assert!(has_response(
                &dispatch,
                Routes::PLAY,
                WsResponseCode::ERROR_FORMAT
            ));
            let state = state.lock().unwrap();
            assert!(!state.action_received());
            assert!(state.current_play.is_empty());
        }
    }

    #[test]
    fn explicit_empty_cards_remain_a_legal_pass() {
        let (mut room_service, handler, state) = playable_request_state();

        let dispatch =
            handler.handle_play(&mut room_service, 2, serde_json::json!({ "cards": [] }));

        assert!(has_response(&dispatch, Routes::PLAY, WsResponseCode::OK));
        assert!(dispatch.messages.iter().any(|message| {
            matches!(
                &message.payload,
                OutboundPayload::Event(event)
                    if event.code == WsCode::PLAY as i32 && event.data["cards"] == serde_json::json!([])
            )
        }));
        assert!(state.lock().unwrap().action_received());
    }
}
