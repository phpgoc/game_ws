//! 房间公共路由和控制请求。

use super::*;

impl RoomService {
    /// 处理指定游戏 ID 的通用房间路由；不属于通用层的路由返回 `None`。
    pub fn handle_common_request<F>(
        &mut self,
        session_id: SessionId,
        request: &ClientRequest,
        game_id: GameId,
        room_settings_builder: F,
    ) -> Option<Dispatch>
    where
        F: Fn() -> SettingsBuilderResult,
    {
        self.handle_common_request_with_game_acceptance(
            session_id,
            request,
            |requested| requested == game_id,
            room_settings_builder,
        )
    }

    /// 处理通用房间路由，并用调用方提供的规则校验客户端请求的游戏 ID。
    pub fn handle_common_request_with_game_acceptance<F, A>(
        &mut self,
        session_id: SessionId,
        request: &ClientRequest,
        accepts_game_id: A,
        room_settings_builder: F,
    ) -> Option<Dispatch>
    where
        F: Fn() -> SettingsBuilderResult,
        A: Fn(GameId) -> bool,
    {
        self.handle_common_request_with_game_identity(
            session_id,
            request,
            accepts_game_id,
            None,
            room_settings_builder,
        )
    }

    /// 处理带已验证官方用户身份的通用房间请求。
    pub fn handle_common_request_with_game_identity<F, A>(
        &mut self,
        session_id: SessionId,
        request: &ClientRequest,
        accepts_game_id: A,
        official_user_id: Option<i32>,
        room_settings_builder: F,
    ) -> Option<Dispatch>
    where
        F: Fn() -> SettingsBuilderResult,
        A: Fn(GameId) -> bool,
    {
        self.sessions.entry(session_id).or_default();
        match request.route {
            r if r == Routes::JOIN as i32 => Some(self.handle_join_request(
                session_id,
                &request.data,
                accepts_game_id,
                official_user_id,
                room_settings_builder,
            )),
            r if r == Routes::QUIT as i32 => Some(self.handle_quit_request(session_id)),
            r if r == Routes::DISBAND as i32 => Some(self.handle_disband_request(session_id)),
            r if r == Routes::SETTING as i32 => {
                Some(self.handle_setting_request(session_id, &request.data))
            }
            r if r == Routes::MESSAGE as i32 => {
                Some(self.handle_message_request(session_id, &request.data))
            }
            r if r == Routes::PAUSE as i32 => Some(self.handle_pause_request(session_id)),
            r if r == Routes::RESUME as i32 => Some(self.handle_resume_request(session_id)),
            r if r == Routes::AWAY as i32 => Some(self.handle_away_request(session_id)),
            r if r == Routes::BACK as i32 => Some(self.handle_back_request(session_id)),
            r if r == Routes::ADD_AI as i32 => {
                Some(self.handle_add_ai_request(session_id, &request.data))
            }
            r if r == Routes::REMOVE_AI as i32 => {
                Some(self.handle_remove_ai_request(session_id, &request.data))
            }
            r if r == Routes::SWAP as i32 => {
                Some(self.handle_swap_request(session_id, &request.data))
            }
            _ => None,
        }
    }

    pub(super) fn handle_disband_request(&mut self, session_id: SessionId) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::DISBAND as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) != Some(0) {
            return self.error_response(
                session_id,
                Routes::DISBAND as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        self.disband_room(session_id, &mut dispatch);
        self.push_ok_response(&mut dispatch, session_id, Routes::DISBAND as i32);
        dispatch
    }

    pub(super) fn handle_message_request(
        &mut self,
        session_id: SessionId,
        data: &Value,
    ) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::MESSAGE as i32, &mut dispatch) {
            return dispatch;
        }
        let Ok(payload) = Self::parse_payload_ref::<WsMessageRequest>(data) else {
            return self.error_response(
                session_id,
                Routes::MESSAGE as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        if payload.message.len() > MAX_CHAT_MESSAGE_BYTES {
            return self.error_response(
                session_id,
                Routes::MESSAGE as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(
                session_id,
                Routes::MESSAGE as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        self.broadcast_except(
            &room_key,
            session_id,
            WsCode::MESSAGE as i32,
            WsMessageEvent {
                name: self.session_name(session_id),
                message: payload.message,
            },
            &mut dispatch,
        );
        self.push_ok_response(&mut dispatch, session_id, Routes::MESSAGE as i32);
        dispatch
    }

    pub(super) fn handle_pause_request(&mut self, session_id: SessionId) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::PAUSE as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) != Some(0) {
            return self.error_response(
                session_id,
                Routes::PAUSE as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(
                session_id,
                Routes::PAUSE as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        {
            let Some(entry) = self.rooms.get_mut(&room_key) else {
                return self.error_response(
                    session_id,
                    Routes::PAUSE as i32,
                    WsResponseCode::NOT_LOGIN,
                );
            };
            if entry.state.is_paused() {
                return self.error_response(
                    session_id,
                    Routes::PAUSE as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            entry.state.pause();
        }
        self.broadcast_except(
            &room_key,
            session_id,
            WsCode::PAUSE as i32,
            WsNameEvent {
                name: self.session_name(session_id),
            },
            &mut dispatch,
        );
        self.push_ok_response(&mut dispatch, session_id, Routes::PAUSE as i32);
        dispatch
    }

    pub(super) fn handle_quit_request(&mut self, session_id: SessionId) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::QUIT as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) == Some(0) {
            self.disband_room(session_id, &mut dispatch);
        } else {
            self.quit_room(session_id, &mut dispatch);
        }
        self.push_ok_response(&mut dispatch, session_id, Routes::QUIT as i32);
        dispatch
    }

    pub(super) fn handle_resume_request(&mut self, session_id: SessionId) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::RESUME as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) != Some(0) {
            return self.error_response(
                session_id,
                Routes::RESUME as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(
                session_id,
                Routes::RESUME as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        {
            let Some(entry) = self.rooms.get_mut(&room_key) else {
                return self.error_response(
                    session_id,
                    Routes::RESUME as i32,
                    WsResponseCode::NOT_LOGIN,
                );
            };
            if !entry.state.is_paused() {
                return self.error_response(
                    session_id,
                    Routes::RESUME as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            entry.state.resume();
        }
        self.broadcast_except(
            &room_key,
            session_id,
            WsCode::RESUME as i32,
            WsNameEvent {
                name: self.session_name(session_id),
            },
            &mut dispatch,
        );
        self.push_ok_response(&mut dispatch, session_id, Routes::RESUME as i32);
        dispatch
    }

    pub(super) fn handle_setting_request(
        &mut self,
        session_id: SessionId,
        data: &Value,
    ) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::SETTING as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) != Some(0) {
            return self.error_response(
                session_id,
                Routes::SETTING as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(
                session_id,
                Routes::SETTING as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        let Ok(payload) = Self::parse_payload_ref::<share_type_public::WsSettingPayload>(data)
        else {
            return self.error_response(
                session_id,
                Routes::SETTING as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        match self.update_room_settings(session_id, &payload) {
            Ok(()) => {
                let current_configs = self
                    .rooms
                    .get(&room_key)
                    .map(|e| e.configs.clone())
                    .unwrap_or_default();
                self.push_response_with_data(
                    session_id,
                    Routes::SETTING as i32,
                    WsResponseCode::OK,
                    share_type_public::WsSettingPayload {
                        current_configs: current_configs.clone(),
                    },
                    &mut dispatch,
                );
                self.broadcast_except(
                    &room_key,
                    session_id,
                    WsCode::SETTING as i32,
                    share_type_public::WsSettingPayload { current_configs },
                    &mut dispatch,
                );
                dispatch
            }
            Err(_) => self.error_response(
                session_id,
                Routes::SETTING as i32,
                WsResponseCode::ERROR_FORMAT,
            ),
        }
    }

    pub(super) fn handle_swap_request(&mut self, session_id: SessionId, data: &Value) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::SWAP as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) != Some(0) {
            return self.error_response(
                session_id,
                Routes::SWAP as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Ok(payload) = Self::parse_payload_ref::<WsSwapPositionPayload>(data) else {
            return self.error_response(
                session_id,
                Routes::SWAP as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        let pos_a = payload.a;
        let pos_b = payload.b;
        if pos_a == pos_b {
            return self.error_response(
                session_id,
                Routes::SWAP as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        }
        if pos_a == 0 || pos_b == 0 {
            return self.error_response(
                session_id,
                Routes::SWAP as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(session_id, Routes::SWAP as i32, WsResponseCode::NOT_LOGIN);
        };
        if !self.room_supports_official_swap(&room_key) {
            return self.error_response(
                session_id,
                Routes::SWAP as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        // Collect session IDs before mutating
        let sid_a;
        let sid_b;
        {
            let Some(entry) = self.rooms.get(&room_key) else {
                return self.error_response(
                    session_id,
                    Routes::SWAP as i32,
                    WsResponseCode::NOT_LOGIN,
                );
            };
            if !entry.state.can_accept_players()
                || entry.state.is_ai_position(pos_a)
                || entry.state.is_ai_position(pos_b)
            {
                return self.error_response(
                    session_id,
                    Routes::SWAP as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let players = entry.state.players();
            let (sid_a_ref, _) = match players.get(&pos_a) {
                Some(val) => val,
                None => {
                    return self.error_response(
                        session_id,
                        Routes::SWAP as i32,
                        WsResponseCode::NO_PERMISSION,
                    );
                }
            };
            let (sid_b_ref, _) = match players.get(&pos_b) {
                Some(val) => val,
                None => {
                    return self.error_response(
                        session_id,
                        Routes::SWAP as i32,
                        WsResponseCode::NO_PERMISSION,
                    );
                }
            };
            sid_a = *sid_a_ref;
            sid_b = *sid_b_ref;
        }
        // Update state
        if let Some(entry) = self.rooms.get_mut(&room_key) {
            entry.state.swap_player(pos_a, pos_b);
            let user_a = entry.official_user_ids_by_position.remove(&pos_a);
            let user_b = entry.official_user_ids_by_position.remove(&pos_b);
            if let Some(user_id) = user_b {
                entry.official_user_ids_by_position.insert(pos_a, user_id);
            }
            if let Some(user_id) = user_a {
                entry.official_user_ids_by_position.insert(pos_b, user_id);
            }
            let token_a = entry.rejoin_tokens_by_position.remove(&pos_a);
            let token_b = entry.rejoin_tokens_by_position.remove(&pos_b);
            if let Some(token) = token_b {
                entry.rejoin_tokens_by_position.insert(pos_a, token);
            }
            if let Some(token) = token_a {
                entry.rejoin_tokens_by_position.insert(pos_b, token);
            }
        }
        // Update session positions
        if let Some(s) = self.sessions.get_mut(&sid_a) {
            s.position = Some(pos_b);
        }
        if let Some(s) = self.sessions.get_mut(&sid_b) {
            s.position = Some(pos_a);
        }

        self.broadcast(
            &room_key,
            WsCode::SWAP as i32,
            WsSwapPositionPayload { a: pos_a, b: pos_b },
            &mut dispatch,
        );

        // 如果 position 0 (房主) 换了新人，给新房主发建房参数响应。
        if pos_a == 0 || pos_b == 0 {
            let entry = self.rooms.get(&room_key).unwrap();
            let owner_sid = if pos_a == 0 { sid_b } else { sid_a };
            self.push_response_with_data(
                owner_sid,
                Routes::SWAP as i32,
                WsResponseCode::OK,
                share_type_public::WsCreateResponse {
                    param_descriptions: entry.param_descriptions.clone(),
                    settlement_time: config_value(&entry.configs, "settlement_time", 5),
                },
                &mut dispatch,
            );
        }

        self.push_ok_response(&mut dispatch, session_id, Routes::SWAP as i32);
        dispatch
    }
}
