//! Room membership, settings, and common request handling.
//!
//! 房间服务只维护成员、房主、配置和通用状态，不了解具体游戏规则；游戏
//! handler 通过这里的快照、session 通道和广播接口实现自己的状态机。

mod ai_allocation;
mod ai_control;
mod background;
mod cleanup;
mod departure;
mod failure;
mod initialization;
mod join;
pub(crate) mod join_validation;
mod model;
mod requests;
mod shutdown;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::callback;

use crate::official::{OfficialMatchHandle, OfficialMatchInfo, OfficialPlayerSession};
use anyhow::Context;
use rand::TryRngCore;
use serde::de::DeserializeOwned;
use serde_json::Value;
use share_type_public::{
    CommonEvent, GameId, GameParam, Routes, WsAddAiRequest, WsCode, WsJoinRequest,
    WsMessageRequest, WsPositionEvent, WsRemoveAiRequest, WsResponseCode, WsSwapPositionPayload,
    WsWithoutDataResponse,
    ws::WsResponse,
    ws::{WsMessageEvent, WsNameEvent},
};

pub use background::{GameLoopGuard, GameLoopRegistration};
pub(crate) use failure::GameRequestFailureToken;
pub use model::{
    ClientRequest, Delivery, Dispatch, OutboundPayload, RequestResponse, RoomIdentity, SessionId,
    SettingsBuilderResult,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfficialStartIdentity {
    room: RoomIdentity,
    pub room_key: String,
    pub session_id: String,
    pub user_id: i32,
}

const AI_SESSION_ID_BASE: SessionId = 9_000_000_000_000_000_000;
const MAX_ROOMS: usize = 1_000;
// Bound seat-range scans in JOIN and AI allocation; current official games use at most eight seats.
const MAX_ROOM_PLAYERS: usize = 64;
const MAX_ROOM_KEY_BYTES: usize = 128;
const MAX_PLAYER_NAME_BYTES: usize = 64;
const MAX_AVATAR_URL_BYTES: usize = 1_024;
const MAX_OFFICIAL_SESSION_ID_BYTES: usize = 512;
const REJOIN_TOKEN_LENGTH: usize = 64;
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
    claims: HashMap<i32, Arc<crate::runtime::UserRoomClaimReservation>>,
    rejoin_tokens_by_position: HashMap<usize, String>,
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
    pub(crate) room_key: String,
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

fn new_rejoin_token() -> anyhow::Result<String> {
    let mut bytes = [0; 32];
    rand::rng()
        .try_fill_bytes(&mut bytes)
        .context("failed to generate room rejoin token")?;

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        token.push(HEX[(byte >> 4) as usize] as char);
        token.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(token)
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
        Self::for_handler(ai_players_enabled, None)
    }

    pub(crate) fn for_handler(
        ai_players_enabled: bool,
        scope: Option<Arc<dyn crate::OfficialTaskScope>>,
    ) -> Self {
        Self {
            ai_players_enabled,
            official_tasks: crate::official::OfficialTasks::new(scope),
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
            | GameId::BOTH_HOLD_EM
            | GameId::OPEN_ALL_HOLD_EM
            | GameId::FOUR_HOLD_EM
            | GameId::FOUR_ALL_HOLD_EM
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

    /// 借用请求 JSON，只复制目标业务类型使用的字段。
    fn parse_payload_ref<T: DeserializeOwned>(value: &Value) -> Result<T, serde_json::Error> {
        T::deserialize(value)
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

    /// 将房间的数值设置固定在当前值，后续加入和重连也能收到相同的范围。
    pub fn lock_room_range(&mut self, room_key: &str, key: &str) {
        let Some(entry) = self.rooms.get_mut(room_key) else {
            return;
        };
        if let Some(GameParam::Range(range)) = entry.param_descriptions.get_mut(key) {
            range.min = range.default;
            range.max = range.default;
        }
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
        for (key, param) in &entry.param_descriptions {
            if let GameParam::Range(range) = param
                && range.min == range.max
                && configs.get(key) != entry.configs.get(key)
            {
                return Err(format!("Setting is locked: {key}"));
            }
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
        self.refresh_session_membership(session_id, enabled, &mut Dispatch::default())
    }

    /// JOIN 或 START 复核时，已在托管的真人可能失去资格，旁观的客户端也需更新。
    pub(crate) fn refresh_session_membership(
        &mut self,
        session_id: SessionId,
        enabled: bool,
        dispatch: &mut Dispatch,
    ) -> bool {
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
        let stop_takeover = !enabled && entry.state.is_ai_takeover_position(position);
        entry.state.set_member_position(position, enabled);
        entry.membership_checked_positions.insert(position);
        if stop_takeover {
            self.broadcast_connected(
                &room_key,
                WsCode::AWAY as i32,
                WsPositionEvent {
                    position: position as i32,
                    is_ai_takeover: false,
                },
                dispatch,
            );
        }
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
                room: RoomIdentity(Arc::downgrade(&entry.identity)),
                room_key: room_key.clone(),
                session_id: session_token.clone(),
                user_id,
            }
        })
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

    pub(crate) fn claim_for_rejoin(
        &self,
        room: &str,
        user: i32,
        session: SessionId,
    ) -> Option<Arc<crate::runtime::UserRoomClaimReservation>> {
        let entry = self.rooms.get(room)?;
        let (_, existing) = self.player_by_official_user_id(room, user)?;
        if existing != session && self.session_active_in_room(existing, room) {
            return None;
        }
        entry.claims.get(&user).cloned()
    }

    pub(crate) fn attach_claim(
        &mut self,
        reservation: Arc<crate::runtime::UserRoomClaimReservation>,
    ) {
        reservation.cancel_expiration_task();
        if let Some(entry) = self.rooms.get_mut(&reservation.claim.room_key) {
            entry.claims.insert(reservation.claim.user_id, reservation);
        }
    }

    pub(crate) fn drain_claims(&mut self) -> Vec<Arc<crate::runtime::UserRoomClaimReservation>> {
        self.rooms
            .values_mut()
            .flat_map(|entry| entry.claims.drain().map(|(_, claim)| claim))
            .collect()
    }

    pub(crate) fn departure_claims(
        &self,
        session: SessionId,
        route: i32,
    ) -> Vec<Arc<crate::runtime::UserRoomClaimReservation>> {
        if route != Routes::QUIT as i32 && route != Routes::DISBAND as i32 {
            return Vec::new();
        }
        let Some(state) = self.sessions.get(&session) else {
            return Vec::new();
        };
        let Some(entry) = state.room_key.as_ref().and_then(|key| self.rooms.get(key)) else {
            return Vec::new();
        };
        if state.position == Some(0) {
            entry.claims.values().cloned().collect()
        } else {
            state
                .official_user_id
                .and_then(|id| entry.claims.get(&id).cloned())
                .into_iter()
                .collect()
        }
    }

    pub(crate) fn session_claim_reservation(
        &self,
        session: SessionId,
    ) -> Option<Arc<crate::runtime::UserRoomClaimReservation>> {
        let state = self.sessions.get(&session)?;
        let entry = self.rooms.get(state.room_key.as_ref()?)?;
        entry.claims.get(&state.official_user_id?).cloned()
    }

    pub(crate) fn expire_claim(
        &mut self,
        claim: &crate::UserRoomClaim,
        disconnected: SessionId,
    ) -> Option<Arc<crate::runtime::UserRoomClaimReservation>> {
        let (position, existing) =
            self.player_by_official_user_id(&claim.room_key, claim.user_id)?;
        let entry = self.rooms.get_mut(&claim.room_key)?;
        if disconnected != existing
            || !entry.state.is_disconnected(position)
            || entry.claims.get(&claim.user_id)?.claim.owner != claim.owner
        {
            return None;
        }
        if position != 0 && !entry.state.position_reserved_for_join(position) {
            entry.official_user_ids_by_position.remove(&position);
            entry.membership_checked_positions.remove(&position);
            entry.state.remove_player(position);
        }
        entry.claims.remove(&claim.user_id)
    }

    /// 返回当前连接的官方用户 ID 与 session，用于拦截重新登录后的旧连接。
    pub fn official_session_for_user(&self, session_id: SessionId) -> Option<(i32, String)> {
        let session = self.sessions.get(&session_id)?;
        Some((
            session.official_user_id?,
            session.official_session_id.clone()?,
        ))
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

    #[cfg(test)]
    pub(crate) fn rejoin_token_for_name(&self, room_key: &str, name: &str) -> Option<String> {
        let entry = self.rooms.get(room_key)?;
        let players = entry.state.players();
        let (position, _) = players
            .iter()
            .find(|(_, (_, player_name))| player_name == name)?;
        entry.rejoin_tokens_by_position.get(position).cloned()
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
                    && !entry
                        .official_user_ids_by_position
                        .get(position)
                        .is_some_and(|user| entry.claims.contains_key(user))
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
        if let Some(&removed) = payload.current_configs.get("removed_ranks") {
            let capacity = share_type_public::games::texas_hold_em::holdem_capacity(
                entry.game_id, removed,
            )
            .ok_or("Invalid deck size")?;
            if entry.state.players().keys().any(|&seat| seat >= capacity) {
                return Err("The selected deck cannot cover every occupied seat".to_string());
            }
            entry.max_players = capacity;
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
