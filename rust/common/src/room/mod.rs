//! Room membership, settings, and common request handling.
//!
//! 房间服务只维护成员、房主、配置和通用状态，不了解具体游戏规则；游戏
//! handler 通过这里的快照、session 通道和广播接口实现自己的状态机。

mod ai_allocation;
mod background;
mod cleanup;
mod departure;
mod failure;
mod initialization;
pub(crate) mod join_validation;
mod model;
mod shutdown;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::official::{OfficialMatchHandle, OfficialMatchInfo, OfficialPlayerSession};
use serde::de::DeserializeOwned;
use serde_json::Value;
use share_type_public::{
    CommonEvent, GameId, GameParam, Routes, WsAddAiRequest, WsCode, WsJoinRequest,
    WsMessageRequest, WsPositionEvent, WsRemoveAiRequest, WsResponseCode, WsSwapPositionPayload,
    WsWithoutDataResponse,
    ws::WsResponse,
    ws::{WsMessageEvent, WsNameEvent},
};

pub use background::GameLoopGuard;
pub(crate) use failure::GameRequestFailureToken;
pub use model::{
    ClientRequest, Delivery, Dispatch, OutboundPayload, RequestResponse, RoomIdentity, SessionId,
    SettingsBuilderResult,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfficialStartIdentity {
    pub room_key: String,
    pub session_id: String,
    pub user_id: i32,
}

const AI_SESSION_ID_BASE: SessionId = 9_000_000_000_000_000_000;
const MAX_ROOMS: usize = 1_000;
const MAX_ROOM_KEY_BYTES: usize = 128;
const MAX_PLAYER_NAME_BYTES: usize = 64;
const MAX_AVATAR_URL_BYTES: usize = 1_024;
const MAX_OFFICIAL_SESSION_ID_BYTES: usize = 512;
const MAX_CHAT_MESSAGE_BYTES: usize = 4 * 1024;

/// 一个房间，由 password（room_key）标识。
/// `configs` — 可配置参数的当前值（HashMap<String, i32>）。
/// `param_descriptions` — 参数描述（GameParam），创建时由游戏提供。
/// `state` — 游戏状态，始终存在（首个 JOIN 时创建），玩家列表在 CommonGameState.players 里。
struct RoomEntry {
    identity: Arc<()>,
    game_loop_identity: Arc<()>,
    game_id: GameId,
    configs: HashMap<String, i32>,
    param_descriptions: HashMap<String, GameParam>,
    min_players: usize,
    max_players: usize,
    state: Box<dyn crate::game_state::GameState>,
    official_match: Option<OfficialMatchHandle>,
    pending_cleanup_generation: Option<u64>,
    owner_disconnected_at: Option<tokio::time::Instant>,
    cleanup_task: Option<tokio::task::AbortHandle>,
    membership_checked_positions: HashSet<usize>,
    official_user_ids_by_position: HashMap<usize, i32>,
}

impl Drop for RoomEntry {
    fn drop(&mut self) {
        if let Some(task) = self.cleanup_task.take() {
            task.abort();
        }
        if let Some(official_match) = &self.official_match {
            official_match.finish();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoomCleanupToken {
    room_key: String,
    generation: u64,
    force: bool,
    pub(crate) disconnected_at: tokio::time::Instant,
}

#[derive(Debug, Default)]
pub struct RoomService {
    sessions: HashMap<SessionId, SessionState>,
    rooms: HashMap<String, RoomEntry>,
    next_ai_sequence: u64,
    next_cleanup_generation: u64,
    ai_players_enabled: bool,
    official_tasks: crate::official::OfficialTasks,
}

#[derive(Debug, Default)]
struct SessionState {
    name: Option<String>,
    room_key: Option<String>,
    position: Option<usize>,
    official_session_id: Option<String>,
    official_user_id: Option<i32>,
}

fn config_value(configs: &HashMap<String, i32>, key: &str, default: i32) -> i32 {
    configs.get(key).copied().unwrap_or(default)
}

impl std::fmt::Debug for RoomEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomEntry")
            .field("game_id", &self.game_id)
            .field("configs", &self.configs)
            .field("param_descriptions", &self.param_descriptions.len())
            .field("min_players", &self.min_players)
            .field("max_players", &self.max_players)
            .field("official_match", &self.official_match)
            .field("state", &format_args!("<GameState>"))
            .finish()
    }
}

impl RoomService {
    /// 创建房间服务，并指定是否允许房主在房间中添加 AI 玩家。
    pub fn with_ai_players_enabled(ai_players_enabled: bool) -> Self {
        Self {
            ai_players_enabled,
            ..Self::default()
        }
    }

    /// 向房间状态中的全部玩家广播一条事件。
    pub fn broadcast<T: serde::Serialize>(
        &self,
        room_key: &str,
        code: i32,
        payload: T,
        dispatch: &mut Dispatch,
    ) {
        let Some(entry) = self.rooms.get(room_key) else {
            return;
        };
        let data = serde_json::to_value(payload).unwrap_or(Value::Null);
        for (_, (sid, _)) in entry.state.players() {
            dispatch.messages.push(Delivery {
                recipient: sid,
                payload: OutboundPayload::Event(CommonEvent {
                    code,
                    data: data.clone(),
                }),
            });
        }
    }

    /// 向房间中当前连接的会话广播事件，而不读取游戏状态。
    ///
    /// 适用于请求处理器：运行时已持有 `RoomService` 锁，而游戏循环可能先持有
    /// 游戏状态锁再等待 `RoomService`；此处读取 `entry.state.players()` 会反转锁顺序并死锁。
    pub fn broadcast_connected<T: serde::Serialize>(
        &self,
        room_key: &str,
        code: i32,
        payload: T,
        dispatch: &mut Dispatch,
    ) {
        let data = serde_json::to_value(payload).unwrap_or(Value::Null);
        for sid in self.connected_session_ids(room_key) {
            dispatch.messages.push(Delivery {
                recipient: sid,
                payload: OutboundPayload::Event(CommonEvent {
                    code,
                    data: data.clone(),
                }),
            });
        }
    }

    /// 向房间中除指定会话外的全部玩家广播一条事件。
    pub fn broadcast_except<T: serde::Serialize>(
        &self,
        room_key: &str,
        exclude: SessionId,
        code: i32,
        payload: T,
        dispatch: &mut Dispatch,
    ) {
        let Some(entry) = self.rooms.get(room_key) else {
            return;
        };
        let data = serde_json::to_value(payload).unwrap_or(Value::Null);
        for (_, (sid, _)) in entry.state.players() {
            if sid == exclude {
                continue;
            }
            dispatch.messages.push(Delivery {
                recipient: sid,
                payload: OutboundPayload::Event(CommonEvent {
                    code,
                    data: data.clone(),
                }),
            });
        }
    }

    /// 清除 game state（游戏结束时调用）。
    pub fn clear_room_game_state(&mut self, room_key: &str) {
        self.finish_room_official_match(room_key);
        if let Some(entry) = self.rooms.get_mut(room_key) {
            let common = entry.state.shared_common_state();
            entry.state = Box::new(crate::game_state::SharedGameState::from_common(common));
            entry.game_loop_identity = Arc::new(());
            entry.official_match = None;
        }
    }

    /// 清除 game state，但只在当前房间仍然是同一个 common state 时执行。
    /// 返回是否清理成功，供调用方决定是否发送当前房间的清桌事件。
    pub fn clear_room_game_state_if_same(
        &mut self,
        room_key: &str,
        common: &Arc<std::sync::Mutex<crate::game_state::CommonGameState>>,
    ) -> bool {
        let Some(entry) = self.rooms.get_mut(room_key) else {
            return false;
        };
        let current = entry.state.shared_common_state();
        if !Arc::ptr_eq(&current, common) {
            return false;
        }
        if let Some(official_match) = &entry.official_match {
            official_match.finish();
        }
        entry.state = Box::new(crate::game_state::SharedGameState::from_common(current));
        entry.game_loop_identity = Arc::new(());
        entry.official_match = None;
        true
    }

    /// 为新建立的 WebSocket 连接创建会话记录。
    pub fn connect(&mut self, session_id: SessionId) {
        self.sessions.entry(session_id).or_default();
    }

    /// 返回房间内当前已连接且已占座的全部会话 ID。
    pub fn connected_session_ids(&self, room_key: &str) -> Vec<SessionId> {
        self.sessions
            .iter()
            .filter_map(|(sid, session)| {
                (session.room_key.as_deref() == Some(room_key) && session.position.is_some())
                    .then_some(*sid)
            })
            .collect()
    }

    /// 返回房间内指定座位当前对应的全部连接会话 ID。
    pub fn connected_session_ids_for_position(
        &self,
        room_key: &str,
        position: usize,
    ) -> Vec<SessionId> {
        self.sessions
            .iter()
            .filter_map(|(sid, session)| {
                (session.room_key.as_deref() == Some(room_key)
                    && session.position == Some(position))
                .then_some(*sid)
            })
            .collect()
    }

    fn direct_response(recipient: SessionId, route: i32, code: WsResponseCode) -> Delivery {
        Delivery {
            recipient,
            payload: OutboundPayload::Response(RequestResponse::WithoutData(
                WsWithoutDataResponse {
                    request_id: None,
                    route,
                    code,
                },
            )),
        }
    }

    /// 移除断开的会话、更新房间成员状态，并返回需要发送的事件。
    pub fn disconnect(&mut self, session_id: SessionId) -> Dispatch {
        let (dispatch, cleanup) = self.disconnect_with_cleanup_grace(session_id);
        if let Some(cleanup) = cleanup {
            let defer = cleanup.force && !self.connected_session_ids(&cleanup.room_key).is_empty();
            if !defer {
                self.cleanup_abandoned_room(cleanup);
            }
        }
        dispatch
    }

    fn begin_abandoned_room_cleanup(
        &mut self,
        room_key: &str,
        disconnected_at: tokio::time::Instant,
    ) -> Option<RoomCleanupToken> {
        let owner_disconnected = self
            .rooms
            .get(room_key)
            .is_some_and(|entry| entry.state.is_disconnected(0));
        if (!owner_disconnected && !self.connected_session_ids(room_key).is_empty())
            || !self.rooms.contains_key(room_key)
        {
            return None;
        }
        self.next_cleanup_generation = self.next_cleanup_generation.wrapping_add(1).max(1);
        let generation = self.next_cleanup_generation;
        let entry = self
            .rooms
            .get_mut(room_key)
            .expect("room existence checked");
        if let Some(task) = entry.cleanup_task.take() {
            task.abort();
        }
        // 客人后续断线仍替换清理令牌，但不能延长本次房主断线的宽限期。
        let disconnected_at = if owner_disconnected {
            *entry.owner_disconnected_at.get_or_insert(disconnected_at)
        } else {
            entry.owner_disconnected_at = None;
            disconnected_at
        };
        entry.pending_cleanup_generation = Some(generation);
        Some(RoomCleanupToken {
            room_key: room_key.to_owned(),
            generation,
            force: owner_disconnected,
            disconnected_at,
        })
    }

    /// 由房间持有清理任务；重连、替换令牌或移除房间时取消旧任务。
    pub(crate) fn track_cleanup_task(
        &mut self,
        cleanup: &RoomCleanupToken,
        task: tokio::task::AbortHandle,
    ) {
        let Some(entry) = self
            .rooms
            .get_mut(&cleanup.room_key)
            .filter(|entry| entry.pending_cleanup_generation == Some(cleanup.generation))
        else {
            task.abort();
            return;
        };
        if let Some(previous) = entry.cleanup_task.replace(task) {
            previous.abort();
        }
    }

    /// 仅当令牌仍属于当前空房间时停止游戏并移除房间。
    pub(crate) fn cleanup_abandoned_room(&mut self, cleanup: RoomCleanupToken) -> bool {
        self.cleanup_abandoned_room_with_dispatch(cleanup).is_some()
    }

    /// 到期任务先释放自己的取消句柄，再清理房间并发送解散消息。
    pub(crate) fn complete_scheduled_cleanup(
        &mut self,
        cleanup: RoomCleanupToken,
    ) -> Option<Dispatch> {
        if let Some(entry) = self
            .rooms
            .get_mut(&cleanup.room_key)
            .filter(|entry| entry.pending_cleanup_generation == Some(cleanup.generation))
        {
            entry.cleanup_task.take();
        }
        self.cleanup_abandoned_room_with_dispatch(cleanup)
    }

    /// 构造只发给指定会话的一条通用错误响应。
    pub fn error_response(
        &self,
        session_id: SessionId,
        route: i32,
        code: WsResponseCode,
    ) -> Dispatch {
        Dispatch {
            messages: vec![Self::direct_response(session_id, route, code)],
        }
    }

    fn handle_add_ai_request(&mut self, session_id: SessionId, data: Value) -> Dispatch {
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
        let Ok(payload) = Self::parse_payload::<WsAddAiRequest>(data) else {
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

    fn handle_away_request(&mut self, session_id: SessionId) -> Dispatch {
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

    fn handle_remove_ai_request(&mut self, session_id: SessionId, data: Value) -> Dispatch {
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
        let Ok(payload) = Self::parse_payload::<WsRemoveAiRequest>(data) else {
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

    fn handle_back_request(&mut self, session_id: SessionId) -> Dispatch {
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
                request.data.clone(),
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
                Some(self.handle_message_request(session_id, request.data.clone()))
            }
            r if r == Routes::PAUSE as i32 => Some(self.handle_pause_request(session_id)),
            r if r == Routes::RESUME as i32 => Some(self.handle_resume_request(session_id)),
            r if r == Routes::AWAY as i32 => Some(self.handle_away_request(session_id)),
            r if r == Routes::BACK as i32 => Some(self.handle_back_request(session_id)),
            r if r == Routes::ADD_AI as i32 => {
                Some(self.handle_add_ai_request(session_id, request.data.clone()))
            }
            r if r == Routes::REMOVE_AI as i32 => {
                Some(self.handle_remove_ai_request(session_id, request.data.clone()))
            }
            r if r == Routes::SWAP as i32 => {
                Some(self.handle_swap_request(session_id, request.data.clone()))
            }
            _ => None,
        }
    }

    fn handle_disband_request(&mut self, session_id: SessionId) -> Dispatch {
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

    fn handle_join_request<F>(
        &mut self,
        session_id: SessionId,
        data: Value,
        accepts_game_id: impl Fn(GameId) -> bool,
        official_user_id: Option<i32>,
        room_settings_builder: F,
    ) -> Dispatch
    where
        F: Fn() -> SettingsBuilderResult,
    {
        let Ok(payload) = Self::parse_payload::<WsJoinRequest>(data) else {
            return self.error_response(
                session_id,
                Routes::JOIN as i32,
                WsResponseCode::ERROR_FORMAT,
            );
        };
        let fields_valid = join_validation::is_valid(&payload);
        let password = payload.password;
        let name = payload.name;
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
        if !fields_valid {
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

        if !self.rooms.contains_key(&password) {
            if self.rooms.len() >= MAX_ROOMS {
                return self.error_response(
                    session_id,
                    Routes::JOIN as i32,
                    WsResponseCode::NO_PERMISSION,
                );
            }
            let (settings, param_descriptions) = room_settings_builder();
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

        // — 离开旧房间 —
        let old_room = self
            .sessions
            .get(&session_id)
            .and_then(|item| item.room_key.clone());
        if old_room.as_ref() != Some(&password) {
            let mut tmp = self.sessions.remove(&session_id).unwrap_or_default();
            self.remove_from_current_room(session_id, &mut tmp, &mut dispatch);
            self.sessions.insert(session_id, tmp);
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
        {
            let entry = self.rooms.get_mut(&password).unwrap();
            if entry.state.is_disconnected(position) {
                // A different name replaces the disconnected room member at
                // this position. Removing the old roster entry first also
                // clears its avatar and away state without touching the
                // game-specific, position-keyed hand state.
                entry.state.remove_player(position);
                entry.membership_checked_positions.remove(&position);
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

    fn handle_message_request(&mut self, session_id: SessionId, data: Value) -> Dispatch {
        let mut dispatch = Dispatch::default();
        if !self.require_room_membership(session_id, Routes::MESSAGE as i32, &mut dispatch) {
            return dispatch;
        }
        let Ok(payload) = Self::parse_payload::<WsMessageRequest>(data) else {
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

    fn handle_pause_request(&mut self, session_id: SessionId) -> Dispatch {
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

    fn handle_quit_request(&mut self, session_id: SessionId) -> Dispatch {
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

    fn handle_resume_request(&mut self, session_id: SessionId) -> Dispatch {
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

    fn handle_setting_request(&mut self, session_id: SessionId, data: &Value) -> Dispatch {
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
        let Ok(payload) = Self::parse_payload::<share_type_public::WsSettingPayload>(data.clone())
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

    fn handle_swap_request(&mut self, session_id: SessionId, data: Value) -> Dispatch {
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
        let Ok(payload) = Self::parse_payload::<WsSwapPositionPayload>(data) else {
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

    /// 房间是否暂停。
    pub fn is_room_paused(&self, room_key: &str) -> bool {
        self.rooms
            .get(room_key)
            .map(|e| e.state.is_paused())
            .unwrap_or(false)
    }

    fn mark_disconnected(
        &mut self,
        session_id: SessionId,
        session: &mut SessionState,
        dispatch: &mut Dispatch,
    ) {
        let Some(room_key) = session.room_key.take() else {
            return;
        };
        session.official_session_id = None;
        session.official_user_id = None;
        let mut name = session.name.clone().unwrap_or_default();
        let mut position = session.position.take();
        let recipients = self.connected_session_ids(&room_key);
        if let Some(entry) = self.rooms.get_mut(&room_key) {
            let players = entry.state.players();
            if position.is_none()
                && let Some((pos, (_, player_name))) =
                    players.iter().find(|(_, (sid, _))| *sid == session_id)
            {
                position = Some(*pos);
                if name.is_empty() {
                    name = player_name.clone();
                }
            }

            if let Some(pos) = position {
                entry.state.mark_disconnected(pos);
                if entry.state.is_member_position(pos) && !entry.state.is_ai_position(pos) {
                    entry.state.mark_ai_takeover_position(pos);
                } else {
                    entry.state.clear_ai_takeover_position(pos);
                }
            }

            let Some(pos) = position else {
                return;
            };
            let event = CommonEvent {
                code: WsCode::JOIN as i32,
                data: serde_json::to_value(share_type_public::WsMemberInfo {
                    name,
                    avatar_url: entry.state.player_avatar(pos),
                    position: pos as i32,
                    is_active: false,
                    is_ai: false,
                    away: true,
                    is_ai_takeover: entry.state.is_ai_takeover_position(pos),
                })
                .unwrap_or(Value::Null),
            };
            for recipient in recipients {
                dispatch.messages.push(Delivery {
                    recipient,
                    payload: OutboundPayload::Event(event.clone()),
                });
            }
        }
    }

    fn name_taken_in_room(
        &self,
        room_key: &str,
        name: &str,
        exclude_session_id: Option<SessionId>,
    ) -> bool {
        let Some(entry) = self.rooms.get(room_key) else {
            return false;
        };
        entry.state.players().values().any(|(sid, n)| {
            if exclude_session_id == Some(*sid) {
                return false;
            }
            n == name
        })
    }

    fn next_ai_name(&self, room_key: &str, game_id: GameId, preferred_index: usize) -> String {
        let mut index = preferred_index.max(1);
        let prefix = match game_id {
            GameId::TEXAS_HOLD_EM
            | GameId::OPEN_HOLD_EM
            | GameId::SHORT_DECK_HOLD_EM
            | GameId::OMAHA_HOLD_EM => "Bot",
            _ => "AI",
        };
        loop {
            let name = format!("{} {}", prefix, index);
            if !self.name_taken_in_room(room_key, &name, None) {
                return name;
            }
            index += 1;
        }
    }

    /// 将 JSON 请求数据反序列化为指定类型。
    pub fn parse_payload<T: DeserializeOwned>(value: Value) -> Result<T, serde_json::Error> {
        serde_json::from_value(value)
    }

    fn player_by_name(&self, room_key: &str, name: &str) -> Option<(usize, SessionId)> {
        let entry = self.rooms.get(room_key)?;
        entry
            .state
            .players()
            .into_iter()
            .find_map(|(position, (sid, player_name))| {
                if player_name == name {
                    Some((position, sid))
                } else {
                    None
                }
            })
    }

    fn player_by_official_user_id(
        &self,
        room_key: &str,
        user_id: i32,
    ) -> Option<(usize, SessionId)> {
        let entry = self.rooms.get(room_key)?;
        entry
            .official_user_ids_by_position
            .iter()
            .find_map(|(position, stored_user_id)| {
                if *stored_user_id == user_id {
                    entry
                        .state
                        .players()
                        .get(position)
                        .map(|(session_id, _)| (*position, *session_id))
                } else {
                    None
                }
            })
    }

    /// 向指定会话压入一个不带数据的成功响应。
    pub fn push_ok_response(&self, dispatch: &mut Dispatch, session_id: SessionId, route: i32) {
        dispatch
            .messages
            .push(Self::direct_response(session_id, route, WsResponseCode::OK));
    }

    /// 给指定 session 发响应（带 data）。
    pub fn push_response_with_data<T: serde::Serialize>(
        &self,
        session_id: SessionId,
        route: i32,
        code: WsResponseCode,
        data: T,
        dispatch: &mut Dispatch,
    ) {
        dispatch.messages.push(Delivery {
            recipient: session_id,
            payload: OutboundPayload::Response(RequestResponse::WithData(WsResponse {
                request_id: None,
                route,
                code,
                data: serde_json::to_value(data).unwrap_or(Value::Null),
            })),
        });
    }

    /// 校验会话是否已加入房间；未加入时写入 `NOT_LOGIN` 响应。
    pub fn require_room_membership(
        &self,
        session_id: SessionId,
        route: i32,
        dispatch: &mut Dispatch,
    ) -> bool {
        let logged_in = self
            .sessions
            .get(&session_id)
            .and_then(|item| item.room_key.as_ref())
            .is_some();
        if !logged_in {
            dispatch.messages.push(Self::direct_response(
                session_id,
                route,
                WsResponseCode::NOT_LOGIN,
            ));
        }
        logged_in
    }

    /// 为下一局创建新的公共状态，同时保留当前成员及其座位相关标记。
    pub fn reset_room_common_state_for_new_game(
        &mut self,
        room_key: &str,
    ) -> Option<Arc<std::sync::Mutex<crate::game_state::CommonGameState>>> {
        let entry = self.rooms.get_mut(room_key)?;
        let current = entry.state.shared_common_state();
        let current = current.lock().unwrap();
        let mut next = crate::game_state::CommonGameState::new();
        next.players = current.players.clone();
        next.avatars = current.avatars.clone();
        next.away_positions = current.away_positions.clone();
        next.disconnected_positions = current.disconnected_positions.clone();
        next.ai_positions = current.ai_positions.clone();
        next.member_positions = current.member_positions.clone();
        next.ai_takeover_positions = current.ai_takeover_positions.clone();
        let next = Arc::new(std::sync::Mutex::new(next));
        entry.state = Box::new(crate::game_state::SharedGameState::from_common(Arc::clone(
            &next,
        )));
        entry.game_loop_identity = Arc::new(());
        Some(next)
    }

    /// 获取房间共享 CommonGameState 句柄（供游戏 loop 与 common 同步访问）。
    pub fn room_common_state(
        &self,
        room_key: &str,
    ) -> Option<std::sync::Arc<std::sync::Mutex<crate::game_state::CommonGameState>>> {
        self.rooms
            .get(room_key)
            .map(|entry| entry.state.shared_common_state())
    }

    /// 返回从建房到解散保持稳定的房间标识，换局时仍可关联原房间的数据。
    pub fn room_identity(&self, room_key: &str) -> Option<RoomIdentity> {
        self.rooms
            .get(room_key)
            .map(|entry| RoomIdentity(Arc::downgrade(&entry.identity)))
    }

    /// 获取当前 configs（HashMap 形式，给游戏逻辑用）。
    pub fn room_configs(&self, room_key: &str) -> Option<HashMap<String, i32>> {
        self.rooms.get(room_key).map(|e| e.configs.clone())
    }

    /// 在游戏专用规则校验后，覆盖房间配置并同步参数默认值。
    ///
    /// 游戏可以用它把相互依赖的设置规范化，再由通用 SETTING 路由统一回传
    /// 给房主并广播给其他成员。调用方必须先完成自己的权限和游戏状态校验。
    pub fn replace_room_configs(
        &mut self,
        room_key: &str,
        configs: HashMap<String, i32>,
    ) -> Result<(), String> {
        let entry = self
            .rooms
            .get_mut(room_key)
            .ok_or_else(|| "Room not found".to_owned())?;
        if !entry.state.can_accept_players() {
            return Err("Room settings are locked after the game starts".to_owned());
        }
        if configs
            .keys()
            .any(|key| !entry.param_descriptions.contains_key(key))
        {
            return Err("Unknown setting in replacement config".to_owned());
        }
        entry.configs = configs;
        for (key, value) in &entry.configs {
            if let Some(param) = entry.param_descriptions.get_mut(key) {
                match param {
                    share_type_public::GameParam::Range(range) => range.default = *value,
                    share_type_public::GameParam::Enum(item) => {
                        item.default = (*value).max(0) as usize
                    }
                }
            }
        }
        Ok(())
    }

    /// 返回当前维护的房间数量。
    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }

    /// 判断给定房间标识是否存在。
    pub fn room_exists(&self, room_key: &str) -> bool {
        self.rooms.contains_key(room_key)
    }

    /// 返回房间使用的游戏 ID；房间不存在时返回 `None`。
    pub fn room_game_id(&self, room_key: &str) -> Option<GameId> {
        self.rooms.get(room_key).map(|entry| entry.game_id)
    }

    /// 当前在线真人和原生 AI 人数是否达到开局下限。
    ///
    /// 断线真人的座位仍保留给原玩家重连，但不能在没有连接时满足
    /// 最低人数，否则房主可以在实际在线人数不足时开局。
    pub fn room_is_ready_to_start(&self, room_key: &str) -> bool {
        let Some(entry) = self.rooms.get(room_key) else {
            return false;
        };
        let connected_positions: HashSet<usize> = self
            .sessions
            .values()
            .filter(|session| session.room_key.as_deref() == Some(room_key))
            .filter_map(|session| session.position)
            .collect();
        let count = entry
            .state
            .players()
            .keys()
            .filter(|position| {
                entry.state.is_ai_position(**position) || connected_positions.contains(*position)
            })
            .count();
        count >= entry.min_players
    }

    /// 返回指定会话所属的房间标识。
    pub fn room_key_of(&self, session_id: SessionId) -> Option<String> {
        self.sessions
            .get(&session_id)
            .and_then(|item| item.room_key.as_ref())
            .cloned()
    }

    /// 更新已入房人类座位的官方会员标记；AI 座位和无效会话不会被更新。
    pub fn set_session_active_membership(&mut self, session_id: SessionId, enabled: bool) -> bool {
        let Some(session) = self.sessions.get(&session_id) else {
            return false;
        };
        let (Some(room_key), Some(position)) = (session.room_key.clone(), session.position) else {
            return false;
        };
        let Some(entry) = self.rooms.get_mut(&room_key) else {
            return false;
        };
        if entry.state.is_ai_position(position) {
            return false;
        }
        entry.state.set_member_position(position, enabled);
        entry.membership_checked_positions.insert(position);
        true
    }

    /// 判断房间中指定座位是否拥有有效官方会员标记。
    pub fn room_position_has_active_membership(&self, room_key: &str, position: usize) -> bool {
        self.rooms
            .get(room_key)
            .is_some_and(|entry| entry.state.is_member_position(position))
    }

    /// 判断指定座位是否已经经过官方 JOIN 授权流程记录会员状态。
    pub fn room_position_has_membership_record(&self, room_key: &str, position: usize) -> bool {
        self.rooms
            .get(room_key)
            .is_some_and(|entry| entry.membership_checked_positions.contains(&position))
    }

    /// 返回已验证并绑定到当前房主座位的官方身份，供开局授权刷新使用。
    pub fn official_start_identity(&self, session_id: SessionId) -> Option<OfficialStartIdentity> {
        let session = self.sessions.get(&session_id)?;
        let room_key = session.room_key.as_ref()?;
        if session.position != Some(0) {
            return None;
        }
        let session_token = session.official_session_id.as_ref()?;
        let user_id = session.official_user_id?;
        let entry = self.rooms.get(room_key)?;
        (entry.official_user_ids_by_position.get(&0) == Some(&user_id)).then(|| {
            OfficialStartIdentity {
                room_key: room_key.clone(),
                session_id: session_token.clone(),
                user_id,
            }
        })
    }

    /// 确认异步开局授权期间，发起者仍是同一房间的同一官方房主。
    pub fn is_same_official_start_identity(
        &self,
        session_id: SessionId,
        room_key: &str,
        user_id: i32,
    ) -> bool {
        self.official_start_identity(session_id)
            .is_some_and(|identity| identity.room_key == room_key && identity.user_id == user_id)
    }

    /// 判断房间中指定座位是否处于 AI 临时接管状态。
    pub fn room_position_is_ai_takeover(&self, room_key: &str, position: usize) -> bool {
        self.rooms
            .get(room_key)
            .is_some_and(|entry| entry.state.is_ai_takeover_position(position))
    }

    /// 返回房间内所有成员 (SessionId, name, position, avatar_url)。
    pub fn room_members(&self, room_key: &str) -> Vec<(SessionId, String, usize, String)> {
        let Some(entry) = self.rooms.get(room_key) else {
            return Vec::new();
        };
        entry
            .state
            .players()
            .iter()
            .map(|(pos, (sid, name))| (*sid, name.clone(), *pos, entry.state.player_avatar(*pos)))
            .collect()
    }

    /// 返回房间关联的官方比赛记录 ID。
    pub fn room_official_match_id(&self, room_key: &str) -> Option<i32> {
        self.room_official_match(room_key)?
            .get()
            .map(|info| info.id)
    }

    pub fn room_official_match(&self, room_key: &str) -> Option<OfficialMatchHandle> {
        self.rooms.get(room_key)?.official_match.clone()
    }

    pub fn finish_room_official_match(&self, room_key: &str) {
        if let Some(official_match) = self.room_official_match(room_key) {
            official_match.finish();
        }
    }

    /// 在房间锁外查询缓存和创建数据库记录；每场只派发一次，包括创建尚未完成时。
    /// 回调构造 Future 也在已接受的后台任务中执行；拒绝时不调用回调、不保存比赛句柄。
    pub fn spawn_room_official_match<F, Fut, End, Output>(
        &mut self,
        room_key: &str,
        create: F,
        finish: impl FnOnce(i32) -> End + Send + 'static,
    ) where
        F: FnOnce(Vec<OfficialPlayerSession>, String) -> Fut + Send + 'static,
        End: std::future::Future<Output = Output> + Send + 'static,
        Output: crate::OfficialFinalizerOutput,
        Fut: std::future::Future + Send + 'static,
        Fut::Output: crate::OfficialCreationOutput<(i32, HashMap<usize, i32>)>,
    {
        if self.room_official_match(room_key).is_some() {
            return;
        }
        let sessions = self.room_official_player_sessions(room_key);
        if sessions.is_empty() {
            return;
        }
        let password = room_key.to_owned();
        self.spawn_official_match_task(
            room_key,
            async move {
                crate::OfficialCreationOutput::into_creation_result(
                    create(sessions, password).await,
                )
            },
            finish,
        );
    }

    /// 以开局时已授权的真人座位绑定建局。断线保留的座位仍属于本场参与者。
    pub fn spawn_room_official_match_for_players<F, Fut, End, Output>(
        &mut self,
        room_key: &str,
        create: F,
        finish: impl FnOnce(i32) -> End + Send + 'static,
    ) where
        F: FnOnce(i32, Vec<i32>, String) -> Fut + Send + 'static,
        Fut: std::future::Future + Send + 'static,
        Fut::Output: crate::OfficialCreationOutput<i32>,
        End: std::future::Future<Output = Output> + Send + 'static,
        Output: crate::OfficialFinalizerOutput,
    {
        let Some(entry) = self.rooms.get(room_key) else {
            return;
        };
        if entry.official_match.is_some() {
            return;
        }
        let common = entry.state.shared_common_state();
        let common = common.lock().unwrap();
        let Some(&(owner_session, _)) = common.players.get(&0) else {
            return;
        };
        let Some(owner) = self
            .official_start_identity(owner_session)
            .filter(|identity| identity.room_key == room_key)
        else {
            return;
        };
        let mut positions = common
            .players
            .keys()
            .copied()
            .filter(|position| !common.is_ai_position(*position))
            .collect::<Vec<_>>();
        positions.sort_unstable();
        let mut user_ids_by_position = HashMap::with_capacity(positions.len());
        let mut user_ids = Vec::with_capacity(positions.len());
        for position in positions {
            let Some(&user_id) = entry
                .official_user_ids_by_position
                .get(&position)
                .filter(|id| **id > 0)
            else {
                tracing::warn!(
                    room_key,
                    position,
                    "official match participant has no authorized user ID"
                );
                return;
            };
            user_ids_by_position.insert(position, user_id);
            user_ids.push(user_id);
        }
        drop(common);
        let password = room_key.to_owned();
        let own_user_id = owner.user_id;
        self.spawn_official_match_task(
            room_key,
            async move {
                let id = crate::OfficialCreationOutput::into_creation_result(
                    create(own_user_id, user_ids, password).await,
                )?;
                Ok(id.map(|id| (id, user_ids_by_position)))
            },
            finish,
        );
    }

    fn spawn_official_match_task<End, Output>(
        &mut self,
        room_key: &str,
        create: impl std::future::Future<Output = anyhow::Result<Option<(i32, HashMap<usize, i32>)>>>
        + Send
        + 'static,
        finish: impl FnOnce(i32) -> End + Send + 'static,
    ) where
        End: std::future::Future<Output = Output> + Send + 'static,
        Output: crate::OfficialFinalizerOutput,
    {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(handle) =
            OfficialMatchHandle::spawn(&runtime, self.official_tasks.clone(), create, finish)
        else {
            return;
        };
        if let Some(entry) = self.rooms.get_mut(room_key) {
            entry.official_match = Some(handle);
        }
    }

    /// 判断房间是否支持官方模式的座位交换。
    /// 仅官方斗地主、沈阳麻将、拖拉机和西洋骨牌支持；自建 WS 房间与 P2P 游戏不支持。
    pub fn room_supports_official_swap(&self, room_key: &str) -> bool {
        let Some(entry) = self.rooms.get(room_key) else {
            return false;
        };
        if !matches!(
            entry.game_id,
            GameId::LANDLORD | GameId::SHENYANG_MAHJONG | GameId::TRACTOR | GameId::DOMINOES
        ) {
            return false;
        }
        let human_session_ids = entry
            .state
            .players()
            .into_iter()
            .filter(|(position, _)| !entry.state.is_ai_position(*position))
            .map(|(_, (session_id, _))| session_id)
            .collect::<Vec<_>>();
        !human_session_ids.is_empty()
            && human_session_ids.into_iter().all(|session_id| {
                self.sessions
                    .get(&session_id)
                    .and_then(|session| session.official_session_id.as_deref())
                    .is_some_and(|value| !value.is_empty())
            })
    }

    /// 返回房间内可用于官方结算的真人座位与访问会话信息。
    pub fn room_official_player_sessions(&self, room_key: &str) -> Vec<OfficialPlayerSession> {
        let Some(entry) = self.rooms.get(room_key) else {
            return Vec::new();
        };
        let mut players = entry
            .state
            .players()
            .into_iter()
            .filter_map(|(position, (session_id, _))| {
                if entry.state.is_ai_position(position) {
                    return None;
                }
                let session_id = self
                    .sessions
                    .get(&session_id)
                    .and_then(|session| session.official_session_id.as_ref())
                    .filter(|session_id| !session_id.is_empty())?
                    .clone();
                Some(OfficialPlayerSession {
                    position,
                    session_id,
                    user_id: entry.official_user_ids_by_position.get(&position).copied(),
                })
            })
            .collect::<Vec<_>>();
        players.sort_by_key(|player| player.position);
        players
    }

    /// 返回房间中已验证的真人身份映射，包括断线后仍保留的座位。
    pub fn room_official_user_ids_by_position(&self, room_key: &str) -> HashMap<usize, i32> {
        self.rooms
            .get(room_key)
            .map(|entry| entry.official_user_ids_by_position.clone())
            .unwrap_or_default()
    }

    /// 返回房间中指定座位绑定的官方用户 ID。
    pub fn room_official_user_id(&self, room_key: &str, position: usize) -> Option<i32> {
        self.room_official_match(room_key)?.get()?.user_id(position)
    }

    fn select_position(
        &self,
        room_key: &str,
        max_players: usize,
        session_id: SessionId,
        can_join_new_position: bool,
    ) -> Option<usize> {
        let Some(entry) = self.rooms.get(room_key) else {
            return Some(0);
        };
        let players = entry.state.players();
        // 如果已经在房间中，返回现有位置
        if let Some(pos) = players
            .iter()
            .find_map(|(p, (sid, _))| if *sid == session_id { Some(*p) } else { None })
        {
            return Some(pos);
        }
        // A disconnected lobby seat may be reused. Once a game is running,
        // position_reserved_for_join keeps the seat for its original player.
        (1..max_players)
            .find(|position| {
                entry.state.is_disconnected(*position)
                    && !entry.state.position_reserved_for_join(*position)
            })
            .or_else(|| {
                if !can_join_new_position {
                    return None;
                }
                (0..max_players).find(|position| {
                    !players.contains_key(position)
                        && !entry.state.position_reserved_for_join(*position)
                })
            })
    }

    fn session_active_in_room(&self, session_id: SessionId, room_key: &str) -> bool {
        self.sessions
            .get(&session_id)
            .and_then(|session| session.room_key.as_deref())
            == Some(room_key)
    }

    /// 返回会话登记的玩家名称；不存在时返回空字符串。
    pub fn session_name(&self, session_id: SessionId) -> String {
        self.sessions
            .get(&session_id)
            .and_then(|item| item.name.as_ref())
            .cloned()
            .unwrap_or_default()
    }

    /// 返回会话当前占用的座位。
    pub fn session_position(&self, session_id: SessionId) -> Option<usize> {
        self.sessions
            .get(&session_id)
            .and_then(|item| item.position)
    }

    /// 设置 game state（游戏开始时调用）。
    pub fn set_room_game_state(
        &mut self,
        room_key: &str,
        game: Box<dyn crate::game_state::GameState>,
    ) {
        if let Some(entry) = self.rooms.get_mut(room_key) {
            entry.state = game;
            entry.game_loop_identity = Arc::new(());
        }
    }

    /// 记录官方比赛的对局 ID 及各座位对应的用户 ID。
    pub fn set_room_official_match(
        &mut self,
        room_key: &str,
        match_id: i32,
        user_ids_by_position: HashMap<usize, i32>,
    ) {
        if let Some(entry) = self.rooms.get_mut(room_key) {
            entry.official_match = Some(OfficialMatchHandle::ready(
                OfficialMatchInfo {
                    id: match_id,
                    user_ids_by_position,
                },
                self.official_tasks.clone(),
            ));
        }
    }

    /// 更新房间设置（只能由 position 0 调用）。
    /// 参数来自 SETTING 请求的 `WsSettingPayload`（`{ current_configs: { key: value } }`）。
    /// 验证每个参数：
    ///   - Range：值在 [min, max] 内
    ///   - Enum：值在 options 索引范围内
    ///
    /// 整包验证通过后统一更新 `configs` 和 `param_descriptions` 中的 `default`；
    /// 任意参数无效时保留全部原配置。
    pub fn update_room_settings(
        &mut self,
        session_id: SessionId,
        payload: &share_type_public::WsSettingPayload,
    ) -> Result<(), String> {
        let room_key = self
            .room_key_of(session_id)
            .ok_or_else(|| "Not in any room".to_string())?;
        let entry = self
            .rooms
            .get_mut(&room_key)
            .ok_or_else(|| "Room not found".to_string())?;
        if !entry.state.can_accept_players() {
            return Err("Room settings are locked after the game starts".to_string());
        }
        for (key, val) in &payload.current_configs {
            let Some(param) = entry.param_descriptions.get(key) else {
                return Err(format!("Unknown setting: {}", key));
            };
            match param {
                share_type_public::GameParam::Range(range) => {
                    if *val < range.min || *val > range.max {
                        return Err(format!(
                            "Value {} for '{}' out of range [{}, {}]",
                            val, key, range.min, range.max
                        ));
                    }
                }
                share_type_public::GameParam::Enum(e) => {
                    if *val < 0 || *val as usize >= e.options.len() {
                        return Err(format!(
                            "Value {} for '{}' is not a valid enum index (0..{})",
                            val,
                            key,
                            e.options.len().saturating_sub(1)
                        ));
                    }
                }
            }
        }
        if entry.game_id == GameId::NIANGNIANG {
            use share_type_public::games::niangniang::{PLAYER_COUNT_SETTING, valid_player_count};

            if let Some(&count) = payload.current_configs.get(PLAYER_COUNT_SETTING) {
                let count = count as usize;
                if !valid_player_count(count) {
                    return Err("Niangniang requires four or six players".to_string());
                }
                if entry.state.players().keys().any(|&seat| seat >= count) {
                    return Err("Seats outside the new limit are occupied".to_string());
                }
                entry.min_players = count;
                entry.max_players = count;
            }
        }
        for (key, val) in &payload.current_configs {
            entry.configs.insert(key.clone(), *val);
            // 同步更新 param_descriptions 中的 default
            if let Some(param) = entry.param_descriptions.get_mut(key) {
                match param {
                    share_type_public::GameParam::Range(r) => r.default = *val,
                    share_type_public::GameParam::Enum(e) => e.default = *val as usize,
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "external_tests.rs"]
mod external_tests;
