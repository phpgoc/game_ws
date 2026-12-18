//! 加入房间、座位恢复与成员快照。

use super::*;
use subtle::ConstantTimeEq;

impl RoomService {
    pub(super) fn handle_join_request<F>(
        &mut self,
        session_id: SessionId,
        data: &Value,
        accepts_game_id: impl Fn(GameId) -> bool,
        official_user_id: Option<i32>,
        room_settings_builder: F,
    ) -> Dispatch
    where
        F: Fn() -> SettingsBuilderResult,
    {
        let Ok(payload) = Self::parse_payload_ref::<WsJoinRequest>(data) else {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        let fields_valid = join_validation::is_valid(&payload);
        let password = payload.password;
        let name = payload.name;
        let requested_rejoin_token = payload.rejoin_token.clone();
        let request_id = payload.request_id;
        let official_session_id = (!payload.session_id.is_empty()).then_some(payload.session_id);
        let avatar_url = payload.avatar_url;
        if !accepts_game_id(payload.game_id) {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::WRONG_GAME,
            );
        }
        if !fields_valid
            || requested_rejoin_token.as_ref().is_some_and(|value| {
                value.len() != REJOIN_TOKEN_LENGTH
                    || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        }
        let current_user_id = official_user_id.or_else(|| {
            self.sessions
                .get(&session_id)
                .and_then(|session| session.official_user_id)
        });
        if let Some(current_room) = self.room_key_of(session_id) {
            let current_name = self.session_name(session_id);
            if current_room == password && current_name == name {
                let mut dispatch = Dispatch::default();
                let Some(position) = self.session_position(session_id) else {
                    return self.error_response(
                        session_id,
                        Routes::JOIN as i32,
                        WsResponseCode::NO_PERMISSION,
                    );
                };
                if let Some(entry) = self.rooms.get(&password) {
                    if self.sessions[&session_id].official_user_id != current_user_id {
                        return self.error_response(
                            session_id,
                            Routes::JOIN as i32,
                            WsResponseCode::NO_PERMISSION,
                        );
                    }
                    let existing_members: Vec<share_type_public::WsMemberInfo> = entry
                        .state
                        .players()
                        .iter()
                        .filter(|(p, _)| **p != position)
                        .map(|(p, (_, n))| share_type_public::WsMemberInfo {
                            name: n.clone(),
                            avatar_url: entry.state.player_avatar(*p),
                            position: *p as i32,
                            is_active: entry.state.is_ai_position(*p)
                                || !entry.state.is_disconnected(*p),
                            is_ai: entry.state.is_ai_position(*p),
                            away: entry.state.is_away(*p) || entry.state.is_disconnected(*p),
                            is_ai_takeover: entry.state.is_ai_takeover_position(*p),
                        })
                        .collect();
                    self.push_response_with_data(
                        session_id,
                        Routes::JOIN as i32,
                        WsResponseCode::JOINED,
                        share_type_public::WsJoinResponse {
                            request_id: request_id.clone(),
                            rejoin_token: entry.rejoin_tokens_by_position.get(&position).cloned(),
                            self_position: position as i32,
                            supports_ai_players: self.ai_players_enabled,
                            active_membership: None,
                            paused: entry.state.is_paused(),
                            current_configs: entry.configs.clone(),
                            existing_members,
                            param_descriptions: Some(entry.param_descriptions.clone()),
                            rejoin_data: None,
                        },
                        &mut dispatch,
                    );
                    return dispatch;
                }
            }
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }

        let created_room = !self.rooms.contains_key(&password);
        if created_room {
            if self.rooms.len() >= MAX_ROOMS {
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let (settings, param_descriptions) = room_settings_builder();
            if settings.min_players == 0
                || settings.min_players > settings.max_players
                || settings.max_players > MAX_ROOM_PLAYERS
            {
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            self.rooms.insert(
                password.clone(),
                RoomEntry {
                    identity: Arc::new(()),
                    game_loop_identity: Arc::new(()),
                    game_id: payload.game_id,
                    configs: settings.values,
                    param_descriptions,
                    min_players: settings.min_players,
                    max_players: settings.max_players,
                    state: Box::new(crate::game_state::SharedGameState::new()),
                    official_match: None,
                    pending_cleanup_generation: None,
                    owner_disconnected_at: None,
                    cleanup_task: None,
                    membership_checked_positions: HashSet::new(),
                    official_user_ids_by_position: HashMap::new(),
                    claims: HashMap::new(),
                    rejoin_tokens_by_position: HashMap::new(),
                },
            );
        } else if self
            .rooms
            .get(&password)
            .map(|entry| entry.game_id != payload.game_id)
            .unwrap_or(false)
        {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::WRONG_GAME,
            );
        }

        let mut dispatch = Dispatch::default();

        let existing_player = official_user_id
            .and_then(|user_id| self.player_by_official_user_id(&password, user_id))
            .or_else(|| self.player_by_name(&password, &name));
        if let Some((position, existing_session_id)) = existing_player {
            if self
                .rooms
                .get(&password)
                .map(|entry| entry.state.is_ai_position(position))
                .unwrap_or(false)
            {
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            if self.session_active_in_room(existing_session_id, &password) {
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let has_name_conflict = self.rooms.get(&password).is_some_and(|entry| {
                entry
                    .state
                    .players()
                    .iter()
                    .any(|(other_position, (_, other_name))| {
                        *other_position != position && other_name == &name
                    })
            });
            if has_name_conflict {
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let previous_user_id = self
                .rooms
                .get(&password)
                .and_then(|entry| entry.official_user_ids_by_position.get(&position))
                .copied();
            if previous_user_id.is_some() && previous_user_id != current_user_id {
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let token_matches = self.rooms.get(&password).is_some_and(|entry| {
                entry
                    .rejoin_tokens_by_position
                    .get(&position)
                    .zip(requested_rejoin_token.as_ref())
                    .is_some_and(|(expected, provided)| {
                        bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
                    })
            });
            if previous_user_id.is_none() && !token_matches {
                tracing::warn!(
                    position,
                    "rejected self-hosted room rejoin without a valid token"
                );
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            {
                let entry = self.rooms.get_mut(&password).unwrap();
                entry.state.add_player(position, session_id, &name);
                entry.state.set_avatar(position, &avatar_url);
                if let Some(user_id) = current_user_id {
                    entry
                        .official_user_ids_by_position
                        .insert(position, user_id);
                }
                entry.state.clear_disconnected_position(position);
                entry.membership_checked_positions.remove(&position);
                if position == 0 {
                    entry.pending_cleanup_generation = None;
                    entry.owner_disconnected_at = None;
                    if let Some(task) = entry.cleanup_task.take() {
                        task.abort();
                    }
                }
            }
            {
                let session = self.sessions.entry(session_id).or_default();
                session.name = Some(name.clone());
                session.room_key = Some(password.clone());
                session.position = Some(position);
                session.official_session_id = official_session_id.clone();
                session.official_user_id = current_user_id;
            }

            self.broadcast_except(
                &password,
                session_id,
                WsCode::JOIN as i32,
                share_type_public::WsMemberInfo {
                    name: name.clone(),
                    avatar_url: avatar_url.clone(),
                    position: position as i32,
                    is_active: true,
                    is_ai: false,
                    away: false,
                    is_ai_takeover: false,
                },
                &mut dispatch,
            );

            let entry = self.rooms.get(&password).unwrap();
            let existing_members: Vec<share_type_public::WsMemberInfo> = entry
                .state
                .players()
                .iter()
                .filter(|(p, _)| **p != position)
                .map(|(p, (_, n))| share_type_public::WsMemberInfo {
                    name: n.clone(),
                    avatar_url: entry.state.player_avatar(*p),
                    position: *p as i32,
                    is_active: entry.state.is_ai_position(*p) || !entry.state.is_disconnected(*p),
                    is_ai: entry.state.is_ai_position(*p),
                    away: entry.state.is_away(*p) || entry.state.is_disconnected(*p),
                    is_ai_takeover: entry.state.is_ai_takeover_position(*p),
                })
                .collect();
            self.push_response_with_data(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::JOINED,
                share_type_public::WsJoinResponse {
                    request_id: request_id.clone(),
                    rejoin_token: entry.rejoin_tokens_by_position.get(&position).cloned(),
                    self_position: position as i32,
                    supports_ai_players: self.ai_players_enabled,
                    active_membership: None,
                    paused: entry.state.is_paused(),
                    current_configs: entry.configs.clone(),
                    existing_members,
                    param_descriptions: Some(entry.param_descriptions.clone()),
                    rejoin_data: None,
                },
                &mut dispatch,
            );
            return dispatch;
        }

        // — 检查名字唯一性 & 空位 —
        let max_players = self
            .rooms
            .get(&password)
            .map(|e| e.max_players)
            .unwrap_or(2);
        let can_join_new_position = self
            .rooms
            .get(&password)
            .map(|entry| entry.state.can_join_players())
            .unwrap_or(false);
        let has_disconnected_position = self.rooms.get(&password).is_some_and(|entry| {
            (0..max_players).any(|position| entry.state.is_disconnected(position))
        });
        if !can_join_new_position && !has_disconnected_position {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        if self.name_taken_in_room(&password, &name, Some(session_id)) {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }
        let Some(position) =
            self.select_position(&password, max_players, session_id, can_join_new_position)
        else {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::NO_PERMISSION,
            );
        };
        let existing_user_id = self
            .rooms
            .get(&password)
            .and_then(|entry| entry.official_user_ids_by_position.get(&position))
            .copied();
        if existing_user_id.is_some() && existing_user_id != current_user_id {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::NO_PERMISSION,
            );
        }

        // — 加入 —
        let name_for_event = name.clone();
        let rejoin_token = match requested_rejoin_token {
            Some(token) => token,
            None => match new_rejoin_token() {
                Ok(token) => token,
                Err(error) => {
                    tracing::error!(error = %error, "failed to generate room rejoin token");
                    if created_room {
                        self.rooms.remove(&password);
                    }
                    return self.error_response(
                        session_id,
                        Routes::JOIN as i32,
                        WsResponseCode::NO_PERMISSION,
                    );
                }
            },
        };

        // Only leave the current room after the destination seat and its credentials are ready.
        let old_room = self
            .sessions
            .get(&session_id)
            .and_then(|item| item.room_key.clone());
        if old_room.as_ref() != Some(&password) {
            let mut tmp = self.sessions.remove(&session_id).unwrap_or_default();
            self.remove_from_current_room(session_id, &mut tmp, &mut dispatch);
            self.sessions.insert(session_id, tmp);
        }

        {
            let entry = self.rooms.get_mut(&password).unwrap();
            if entry.state.is_disconnected(position) {
                // A different name replaces the disconnected room member at
                // this position. Removing the old roster entry first also
                // clears its avatar and away state without touching the
                // game-specific, position-keyed hand state.
                entry.state.remove_player(position);
                if let Some(user) = entry.official_user_ids_by_position.get(&position) {
                    entry.claims.remove(user);
                }
                entry.membership_checked_positions.remove(&position);
                entry.rejoin_tokens_by_position.remove(&position);
            }
            entry.state.add_player(position, session_id, &name);
            entry.state.set_avatar(position, &avatar_url);
            if let Some(user_id) = current_user_id {
                entry
                    .official_user_ids_by_position
                    .insert(position, user_id);
            } else {
                entry.official_user_ids_by_position.remove(&position);
            }
            entry
                .rejoin_tokens_by_position
                .insert(position, rejoin_token.clone());
        }

        {
            let session = self.sessions.entry(session_id).or_default();
            session.name = Some(name.clone());
            session.room_key = Some(password.clone());
            session.position = Some(position);
            session.official_session_id = official_session_id;
            session.official_user_id = current_user_id;
        }

        // — 广播 JOIN 事件给其他人 —
        self.broadcast_except(
            &password,
            session_id,
            WsCode::JOIN as i32,
            share_type_public::WsMemberInfo {
                name: name_for_event,
                avatar_url: avatar_url.clone(),
                position: position as i32,
                is_active: true,
                is_ai: false,
                away: false,
                is_ai_takeover: false,
            },
            &mut dispatch,
        );

        // — JOIN 响应（含 current_configs + existing_members） —
        {
            let entry = self.rooms.get(&password).unwrap();
            let existing_members: Vec<share_type_public::WsMemberInfo> = entry
                .state
                .players()
                .iter()
                .filter(|(p, _)| **p != position)
                .map(|(p, (_, n))| share_type_public::WsMemberInfo {
                    name: n.clone(),
                    avatar_url: entry.state.player_avatar(*p),
                    position: *p as i32,
                    is_active: entry.state.is_ai_position(*p) || !entry.state.is_disconnected(*p),
                    is_ai: entry.state.is_ai_position(*p),
                    away: entry.state.is_away(*p) || entry.state.is_disconnected(*p),
                    is_ai_takeover: entry.state.is_ai_takeover_position(*p),
                })
                .collect();
            self.push_response_with_data(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::JOINED,
                share_type_public::WsJoinResponse {
                    request_id: request_id.clone(),
                    rejoin_token: Some(rejoin_token),
                    self_position: position as i32,
                    supports_ai_players: self.ai_players_enabled,
                    active_membership: None,
                    paused: entry.state.is_paused(),
                    current_configs: entry.configs.clone(),
                    existing_members,
                    param_descriptions: Some(entry.param_descriptions.clone()),
                    rejoin_data: None,
                },
                &mut dispatch,
            );
        }
        dispatch
    }
}
