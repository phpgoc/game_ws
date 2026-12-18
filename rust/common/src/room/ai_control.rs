//! AI 座位、托管与返回房间的通用请求。

use super::*;

impl RoomService {
    pub(super) fn handle_add_ai_request(
        &mut self,
        session_id: SessionId,
        data: &Value,
    ) -> Dispatch {
        if !self.ai_players_enabled {
            return self.error_response(
                session_id,
                Routes::ADD_AI as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::ADD_AI as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) != Some(0) {
            return self.error_response(
                session_id,
                Routes::ADD_AI as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(
                session_id,
                Routes::ADD_AI as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        let Ok(payload) = Self::parse_payload_ref::<WsAddAiRequest>(data) else {
            return self.error_response(
                session_id,
                Routes::ADD_AI as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        let requested_count = if payload.count <= 0 {
            1
        } else {
            payload.count.min(8) as usize
        };

        let (game_id, max_players, can_accept_players, existing_players, existing_ai_count) = {
            let Some(entry) = self.rooms.get(&room_key) else {
                return self.error_response(
                    session_id,
                    Routes::ADD_AI as i32,
                    WsResponseCode::NOT_LOGIN,
                );
            };
            (
                entry.game_id,
                entry.max_players,
                entry.state.can_accept_players(),
                entry.state.players(),
                (0..entry.max_players)
                    .filter(|position| entry.state.is_ai_position(*position))
                    .count(),
            )
        };
        if !can_accept_players || existing_players.len() >= max_players {
            return self.error_response(
                session_id,
                Routes::ADD_AI as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }

        // 先读取并预留整批 ID，再修改目标房间。其他房间读取失败只记录待清理项；
        // 目标操作成功前不解绑它们，避免目标回调异常丢弃其解散通知。
        let mut allocation = self.prepare_ai_session_allocation(&room_key);
        let count = requested_count.min(max_players - existing_players.len());
        let mut ids = Vec::with_capacity(count);
        for _ in 0..count {
            let Some(id) = self.allocate_ai_session_id(&mut allocation) else {
                return self.error_response(
                    session_id,
                    Routes::ADD_AI as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            };
            ids.push(id);
        }
        let mut ids = ids.into_iter();
        let mut added = 0usize;
        for position in 0..max_players {
            if added >= requested_count {
                break;
            }
            let occupied = self
                .rooms
                .get(&room_key)
                .map(|entry| entry.state.players().contains_key(&position))
                .unwrap_or(true);
            if occupied {
                continue;
            }

            let Some(ai_session_id) = ids.next() else {
                break;
            };
            let ai_name = self.next_ai_name(&room_key, game_id, existing_ai_count + added + 1);
            {
                let Some(entry) = self.rooms.get_mut(&room_key) else {
                    break;
                };
                entry.state.add_player(position, ai_session_id, &ai_name);
                entry.state.mark_ai_position(position);
            }
            self.broadcast(
                &room_key,
                WsCode::JOIN as i32,
                share_type_public::WsMemberInfo {
                    name: ai_name,
                    avatar_url: String::new(),
                    position: position as i32,
                    is_active: true,
                    is_ai: true,
                    away: false,
                    is_ai_takeover: false,
                },
                &mut dispatch,
            );
            added += 1;
        }

        if added == 0 {
            return self.error_response(
                session_id,
                Routes::ADD_AI as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        self.finish_ai_session_allocation(allocation, &mut dispatch);
        self.push_ok_response(&mut dispatch, session_id, Routes::ADD_AI as i32);
        dispatch
    }

    pub(super) fn handle_away_request(&mut self, session_id: SessionId) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::AWAY as i32, &mut dispatch) {
            return dispatch;
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(session_id, Routes::AWAY as i32, WsResponseCode::NOT_LOGIN);
        };
        let Some(position) = self.session_position(session_id) else {
            return self.error_response(session_id, Routes::AWAY as i32, WsResponseCode::NOT_LOGIN);
        };
        {
            let Some(entry) = self.rooms.get_mut(&room_key) else {
                return self.error_response(
                    session_id,
                    Routes::AWAY as i32,
                    WsResponseCode::NOT_LOGIN,
                );
            };
            if entry.state.is_away(position) {
                return self.error_response(
                    session_id,
                    Routes::AWAY as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            entry.state.mark_away(position);
            // 官方 AI 接管属于会员权益；非会员仍可标记为离开，但不能占用官方 AI。
            if entry.state.is_member_position(position) && !entry.state.is_ai_position(position) {
                entry.state.mark_ai_takeover_position(position);
            }
        }
        let is_ai_takeover = self.room_position_is_ai_takeover(&room_key, position);
        self.broadcast(
            &room_key,
            WsCode::AWAY as i32,
            WsPositionEvent {
                position: position as i32,
                is_ai_takeover,
            },
            &mut dispatch,
        );
        dispatch
    }

    pub(super) fn handle_remove_ai_request(
        &mut self,
        session_id: SessionId,
        data: &Value,
    ) -> Dispatch {
        if !self.ai_players_enabled {
            return self.error_response(
                session_id,
                Routes::REMOVE_AI as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::REMOVE_AI as i32, &mut dispatch) {
            return dispatch;
        }
        if self.session_position(session_id) != Some(0) {
            return self.error_response(
                session_id,
                Routes::REMOVE_AI as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(
                session_id,
                Routes::REMOVE_AI as i32,
                WsResponseCode::NOT_LOGIN,
            );
        };
        let Ok(payload) = Self::parse_payload_ref::<WsRemoveAiRequest>(data) else {
            return self.error_response(
                session_id,
                Routes::REMOVE_AI as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        let Ok(position) = usize::try_from(payload.position) else {
            return self.error_response(
                session_id,
                Routes::REMOVE_AI as i32,
                WsResponseCode::NOT_IN_RANGE,
            );
        };

        let ai_name = {
            let Some(entry) = self.rooms.get(&room_key) else {
                return self.error_response(
                    session_id,
                    Routes::REMOVE_AI as i32,
                    WsResponseCode::NOT_LOGIN,
                );
            };
            if !entry.state.can_accept_players()
                || position >= entry.max_players
                || !entry.state.is_ai_position(position)
            {
                return self.error_response(
                    session_id,
                    Routes::REMOVE_AI as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let Some((_, name)) = entry.state.players().get(&position).cloned() else {
                return self.error_response(
                    session_id,
                    Routes::REMOVE_AI as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            };
            name
        };

        if let Some(entry) = self.rooms.get_mut(&room_key) {
            entry.state.remove_player(position);
            entry.rejoin_tokens_by_position.remove(&position);
        }
        self.broadcast(
            &room_key,
            WsCode::QUIT as i32,
            WsNameEvent { name: ai_name },
            &mut dispatch,
        );
        self.push_ok_response(&mut dispatch, session_id, Routes::REMOVE_AI as i32);
        dispatch
    }

    pub(super) fn handle_back_request(&mut self, session_id: SessionId) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::BACK as i32, &mut dispatch) {
            return dispatch;
        }
        let Some(room_key) = self.room_key_of(session_id) else {
            return self.error_response(session_id, Routes::BACK as i32, WsResponseCode::NOT_LOGIN);
        };
        let Some(position) = self.session_position(session_id) else {
            return self.error_response(session_id, Routes::BACK as i32, WsResponseCode::NOT_LOGIN);
        };
        {
            let Some(entry) = self.rooms.get_mut(&room_key) else {
                return self.error_response(
                    session_id,
                    Routes::BACK as i32,
                    WsResponseCode::NOT_LOGIN,
                );
            };
            if !entry.state.is_away(position) {
                return self.error_response(
                    session_id,
                    Routes::BACK as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            entry.state.clear_away_position(position);
        }
        self.broadcast(
            &room_key,
            WsCode::BACK as i32,
            WsPositionEvent {
                position: position as i32,
                is_ai_takeover: false,
            },
            &mut dispatch,
        );
        dispatch
    }
}
