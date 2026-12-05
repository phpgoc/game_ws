use super::*;

use share_type_public::games::shenyang_mahjong::{
    ShenyangMahjongRoutes, WsShenyangMahjongRequestAck, WsShenyangMahjongStartEvent,
    WsShenyangMahjongStartRequest,
};

impl ShenyangMahjongGameHandler {
    pub(super) fn current_loop_state(
        &self,
        room_service: &RoomService,
        room_key: &str,
    ) -> Option<LoopStateHandle> {
        let state = self.loop_state(room_key)?;
        let room_common = room_service.room_common_state(room_key)?;
        let guard = state.lock();
        // 旧循环可能已中毒但尚未移出索引。只读身份，不能让旧局故障终止同名新房。
        let state_common = match &guard {
            Ok(state) => &state.base,
            Err(error) => &error.get_ref().base,
        };
        if !Arc::ptr_eq(state_common, &room_common) {
            return None;
        }
        // 当前实例中毒仍须失败并由监督层终止，不能恢复为可继续对局的状态。
        let guard = guard.unwrap();
        let is_running = !guard.base.lock().unwrap().stop_requested();
        drop(guard);
        is_running.then_some(state)
    }

    fn handle_play(
        &self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: Value,
    ) -> Dispatch {
        let Some(position) = room_service.session_position(session_id) else {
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
        let Ok(payload) = RoomService::parse_payload::<WsShenyangMahjongPlayRequest>(data) else {
            return room_service.error_response(
                session_id,
                Routes::PLAY as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        let Some(loop_state) = self.current_loop_state(room_service, &room_key) else {
            return room_service.error_response(
                session_id,
                Routes::PLAY as i32,
                WsResponseCode::NO_PERMISSION,
            );
        };

        let configs = room_service.room_configs(&room_key).unwrap_or_default();
        let mut dispatch = Dispatch::default();

        {
            let mut state = loop_state.lock().unwrap();
            if state.phase != ShenyangMahjongPhase::Play
                || state.is_away(position)
                || state.is_ai_controlled_position(position)
                || state.is_disconnected(position)
                || !state.accepts_action_context(session_id, payload.action_context.as_ref())
            {
                return room_service.error_response(
                    session_id,
                    Routes::PLAY as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }

            if state.claim_window.is_some() {
                let (
                    claim_tile,
                    from_position,
                    is_rob_gang,
                    eligible_positions,
                    already_responded,
                    claim_matches_source,
                ) = {
                    let claim_window = state.claim_window.as_ref().unwrap();
                    (
                        claim_window.tile,
                        claim_window.from_position,
                        matches!(claim_window.kind, ClaimWindowKind::RobGang),
                        claim_window.eligible_positions.clone(),
                        claim_window.responses.contains_key(&position),
                        claim_window_matches_source(&state, claim_window),
                    )
                };
                if position == from_position
                    || !eligible_positions.contains(&position)
                    || already_responded
                {
                    return room_service.error_response(
                        session_id,
                        Routes::PLAY as i32,
                        WsResponseCode::NO_PERMISSION,
                    );
                }
                let hand = state.hands.get(&position).cloned().unwrap_or_default();
                let invalid_claim_tile_count = has_impossible_known_tile_count(&state, claim_tile);
                let can_claim_meld = position_can_claim_meld(&state, position);
                let can_claim_gang = position_can_claim_gang(&state, position);
                let response = match payload.action {
                    ShenyangMahjongAction::PASS => ClaimResponse::Pass,
                    ShenyangMahjongAction::HU => {
                        if !claim_matches_source
                            || !can_claim_hu_with_configs(&state, position, claim_tile, &configs)
                        {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        ClaimResponse::Hu
                    }
                    ShenyangMahjongAction::PENG => {
                        if is_rob_gang
                            || !claim_matches_source
                            || invalid_claim_tile_count
                            || !can_claim_meld
                        {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        if !can_peng(&hand, claim_tile) {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        ClaimResponse::Peng
                    }
                    ShenyangMahjongAction::GANG => {
                        if is_rob_gang
                            || !claim_matches_source
                            || invalid_claim_tile_count
                            || !can_claim_gang
                            || state.wall_count() == 0
                        {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        if !can_gang(&hand, claim_tile) {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        ClaimResponse::Gang
                    }
                    ShenyangMahjongAction::CHI => {
                        if is_rob_gang
                            || !claim_matches_source
                            || invalid_claim_tile_count
                            || !can_claim_meld
                            || !position_can_chi(&state, position, &configs)
                        {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        if position != state.next_position(from_position)
                            || !can_chi(&hand, claim_tile, &payload.tiles)
                        {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        ClaimResponse::Chi {
                            consume_tiles: payload.tiles.clone(),
                        }
                    }
                    _ => {
                        return room_service.error_response(
                            session_id,
                            Routes::PLAY as i32,
                            WsResponseCode::NO_PERMISSION,
                        );
                    }
                };

                let all_received = {
                    let claim_window = state.claim_window.as_mut().unwrap();
                    claim_window.responses.insert(position, response);
                    claim_window
                        .eligible_positions
                        .iter()
                        .all(|item| claim_window.responses.contains_key(item))
                };
                state.set_action_received(true);
                if all_received {
                    resolve_claim_window(
                        room_service,
                        &room_key,
                        &mut state,
                        &configs,
                        &mut dispatch,
                    );
                } else if let Some(window) = state.claim_window.as_ref() {
                    // 部分响应后立即刷新所有客户端：已响应者收起动作，
                    // 其余响应者继续看到自己的选项；重连快照沿用同一份过滤规则。
                    let event = build_current_claim_window_event(&state, window, &configs);
                    push_claim_window_events(&state, &mut dispatch, &event);
                }
            } else {
                if state.current_position != position {
                    return room_service.error_response(
                        session_id,
                        Routes::PLAY as i32,
                        WsResponseCode::NO_PERMISSION,
                    );
                }
                if state.is_ting(position) {
                    return room_service.error_response(
                        session_id,
                        Routes::PLAY as i32,
                        WsResponseCode::NO_PERMISSION,
                    );
                }

                match payload.action {
                    ShenyangMahjongAction::DISCARD => {
                        let tile = payload
                            .target_tile
                            .or_else(|| payload.tiles.first().copied())
                            .unwrap_or_default();
                        let Some(hand) = state.hands.get(&position).cloned() else {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        };
                        if !tiles_in_hand(&hand, &[tile]) {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        if !perform_discard_with_ting(
                            room_service,
                            &room_key,
                            &mut state,
                            &configs,
                            &mut dispatch,
                            DiscardAction {
                                position,
                                tile,
                                declare_ting: payload.declare_ting.unwrap_or(false),
                            },
                        ) {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                    }
                    ShenyangMahjongAction::HU => {
                        if !can_self_draw_hu_with_configs(&state, position, &configs) {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                        perform_self_draw_hu(
                            room_service,
                            &room_key,
                            &mut state,
                            &configs,
                            &mut dispatch,
                            position,
                        );
                    }
                    ShenyangMahjongAction::GANG => {
                        let tile = payload
                            .target_tile
                            .or_else(|| payload.tiles.first().copied())
                            .unwrap_or_default();
                        if !can_self_gang_with_configs(&state, position, tile, &configs)
                            || !perform_self_gang(
                                room_service,
                                &room_key,
                                &mut state,
                                &configs,
                                &mut dispatch,
                                position,
                                tile,
                            )
                        {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                    }
                    ShenyangMahjongAction::XI_GANG => {
                        if !perform_xi_gang(
                            room_service,
                            &room_key,
                            &mut state,
                            &configs,
                            &mut dispatch,
                            position,
                            &payload.tiles,
                        ) {
                            return room_service.error_response(
                                session_id,
                                Routes::PLAY as i32,
                                WsResponseCode::NO_PERMISSION,
                            );
                        }
                    }
                    _ => {
                        return room_service.error_response(
                            session_id,
                            Routes::PLAY as i32,
                            WsResponseCode::NO_PERMISSION,
                        );
                    }
                }
            }
        }

        if let Some(request_id) = payload.request_id.filter(|id| !id.is_empty()) {
            room_service.push_response_with_data(
                session_id,
                Routes::PLAY as i32,
                WsResponseCode::OK,
                WsShenyangMahjongRequestAck { request_id },
                &mut dispatch,
            );
        } else {
            room_service.push_ok_response(&mut dispatch, session_id, Routes::PLAY as i32);
        }
        dispatch
    }

    #[cfg(test)]
    pub(super) fn handle_start(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
    ) -> Dispatch {
        self.handle_start_with_data(room_service, session_id, serde_json::json!({}))
    }

    fn handle_start_with_data(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        data: Value,
    ) -> Dispatch {
        let request_id = serde_json::from_value::<WsShenyangMahjongStartRequest>(data)
            .ok()
            .map(|request| request.request_id)
            .filter(|request_id| !request_id.is_empty());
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
        if shared_common_state.lock().unwrap().stop_requested() {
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

        if let Some(existing) = self.loop_state(&room_key) {
            let same_state = {
                let state = existing.lock();
                match &state {
                    Ok(state) => Arc::ptr_eq(&state.base, &shared_common_state),
                    Err(error) => Arc::ptr_eq(&error.get_ref().base, &shared_common_state),
                }
            };
            if same_state {
                drop(existing.lock().unwrap());
                return room_service.error_response(
                    session_id,
                    Routes::START as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            self.loop_states.lock().unwrap().remove(&room_key);
        }

        let loop_state = Arc::new(std::sync::Mutex::new(ShenyangMahjongLoopState::new(
            Arc::clone(&shared_common_state),
        )));
        room_service.set_room_game_state(
            &room_key,
            Box::new(ShenyangMahjongGameState::from_loop_state(Arc::clone(
                &loop_state,
            ))),
        );
        self.loop_states
            .lock()
            .unwrap()
            .insert(room_key.clone(), Arc::clone(&loop_state));

        crate::official::create_match(room_service, &room_key);
        {
            let state = loop_state.lock().unwrap();
            state.set_turn_countdown(0);
        }

        if let (Some(room_service_arc), Some(senders_arc)) =
            (self.room_service.as_ref(), self.senders.as_ref())
        {
            start_game_loop(
                room_key.clone(),
                Arc::clone(&loop_state),
                Arc::clone(room_service_arc),
                Arc::clone(senders_arc),
                Arc::clone(&self.loop_states),
                room_service
                    .game_loop_guard(&room_key)
                    .expect("active game loop"),
            );
        }

        push_room_event(
            room_service,
            &room_key,
            &loop_state.lock().unwrap(),
            &mut dispatch,
            WsCode::START as i32,
            WsShenyangMahjongStartEvent {
                event_context: None,
            },
        );
        if let Some(request_id) = request_id {
            room_service.push_response_with_data(
                session_id,
                Routes::START as i32,
                WsResponseCode::OK,
                WsShenyangMahjongRequestAck { request_id },
                &mut dispatch,
            );
        } else {
            room_service.push_ok_response(&mut dispatch, session_id, Routes::START as i32);
        }
        dispatch
    }

    pub(super) fn loop_state(&self, room_key: &str) -> Option<LoopStateHandle> {
        self.loop_states.lock().unwrap().get(room_key).cloned()
    }

    pub(super) fn prune_stopped_loop_states(&self, room_service: &mut RoomService) {
        let states = self
            .loop_states
            .lock()
            .unwrap()
            .iter()
            .map(|(key, state)| (key.clone(), Arc::clone(state)))
            .collect::<Vec<_>>();
        for (room_key, state) in states {
            let common = state.lock().ok().map(|state| Arc::clone(&state.base));
            let stopping = common
                .as_ref()
                .and_then(|common| common.lock().ok().map(|common| common.stop_requested()));
            if stopping == Some(false) {
                continue;
            }
            {
                let mut states = self.loop_states.lock().unwrap();
                if states
                    .get(&room_key)
                    .is_some_and(|current| Arc::ptr_eq(current, &state))
                {
                    states.remove(&room_key);
                }
            }
            if stopping.is_none() {
                ws_common::tracing::error!(
                    room_key,
                    "discarding poisoned mahjong state from registry"
                );
                continue;
            }
            if let Some(common) = common
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    room_service.clear_room_game_state_if_same(&room_key, &common);
                }))
                .is_err()
            {
                ws_common::tracing::error!(room_key, "failed to clear stopped mahjong room state");
            }
        }
    }
}

impl Default for ShenyangMahjongGameHandler {
    fn default() -> Self {
        Self {
            room_service: None,
            senders: None,
            loop_states: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }
}

impl GameHandler for ShenyangMahjongGameHandler {
    fn supports_ai_players(&self) -> bool {
        cfg!(feature = "official")
    }

    fn allows_game_request_while_paused(&self, route: i32) -> bool {
        route == ShenyangMahjongRoutes::SYNC_TABLE as i32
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
        if matches!(request.route, r if r == Routes::QUIT as i32 || r == Routes::DISBAND as i32) {
            self.prune_stopped_loop_states(room_service);
        }
        if request.route != Routes::JOIN as i32 || !join_succeeded(dispatch, session_id) {
            return;
        }
        let Some(room_key) = room_service.room_key_of(session_id) else {
            return;
        };
        let Some(position) = room_service.session_position(session_id) else {
            return;
        };
        let Some(loop_state) = self.current_loop_state(room_service, &room_key) else {
            return;
        };
        let configs = room_service.room_configs(&room_key).unwrap_or_default();
        let state = loop_state.lock().unwrap();
        push_direct_event(
            &state,
            dispatch,
            session_id,
            WsCode::TABLE_SNAPSHOT as i32,
            build_table_snapshot_event_with_configs(&state, position, &configs),
        );
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        build_shenyang_mahjong_settings()
    }

    fn game_id(&self) -> GameId {
        GameId::SHENYANG_MAHJONG
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        match request.route {
            r if r == ShenyangMahjongRoutes::SYNC_TABLE as i32 => {
                self.handle_sync_table(room_service, session_id, request.data)
            }
            r if r == Routes::START as i32 => {
                self.handle_start_with_data(room_service, session_id, request.data)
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
#[path = "handler/coverage_tests.rs"]
mod coverage_tests;

#[cfg(test)]
#[path = "handler/pruning_tests.rs"]
mod pruning_tests;

#[cfg(test)]
#[path = "handler/manual_control_tests.rs"]
mod manual_control_tests;
