use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use typeshare::typeshare;

use crate::{
    GameParam,
    r#const::{GameId, WsResponseCode},
    games::dominoes::WsDominoesReJoinResponse,
};

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsAddAiRequest {
    #[serde(default)]
    pub count: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsRemoveAiRequest {
    pub position: i32,
}

/// 首个 JOIN 建房后的房主参数响应，以及 SWAP 成房主时的响应。
#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsCreateResponse {
    pub param_descriptions: std::collections::HashMap<String, crate::settings::GameParam>,
    pub settlement_time: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsJoinRequest {
    /// 请求关联标识；旧客户端可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// 断线重连凭据；客户端可在首次 JOIN 前生成，旧客户端省略时由服务端生成。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejoin_token: Option<String>,
    pub name: String,
    pub password: String,
    pub game_id: GameId,
    /// 官方服登录 session id。非官方服、Android 本地服可以不传。
    #[serde(default)]
    pub session_id: String,
    /// 头像 URL（官方为 http 开头的全路径，非官方可为 / 开头的相对路径）。
    #[serde(default)]
    pub avatar_url: String,
}

/// JOIN 响应，发给新人。
#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsJoinResponse {
    /// 回显 JOIN 请求关联标识；旧服务端响应可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// 绑定当前座位和房间生命周期的断线重连凭据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejoin_token: Option<String>,
    pub self_position: i32,
    /// 当前 WS Server 是否支持服务端 AI 玩家。
    #[serde(default)]
    pub supports_ai_players: bool,
    /// 官方服通过 JOIN 授权核验的当前用户会员状态；非官方服省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_membership: Option<bool>,
    /// 房间游戏循环当前是否暂停。
    #[serde(default)]
    pub paused: bool,
    pub current_configs: HashMap<String, i32>,
    pub existing_members: Vec<WsMemberInfo>,
    pub param_descriptions: Option<HashMap<String, GameParam>>,
    pub rejoin_data: Option<WsReJoinResponse>,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsMemberInfo {
    pub name: String,
    pub position: i32,
    /// 头像 URL。
    #[serde(default)]
    pub avatar_url: String,
    pub is_active: bool,
    #[serde(default)]
    pub is_ai: bool,
    /// 玩家当前处于托管或离线状态。
    #[serde(default)]
    pub away: bool,
    /// 官方服会员离开后由完整游戏 AI 接管。
    #[serde(default)]
    pub is_ai_takeover: bool,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsMessageEvent {
    pub name: String,
    pub message: String,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsMessageRequest {
    pub message: String,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsNameEvent {
    pub name: String,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsPositionEvent {
    pub position: i32,
    #[serde(default)]
    pub is_ai_takeover: bool,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsReJoinResponse {
    pub other_cards_numbers: HashMap<i32, i32>,
    pub player_scores: HashMap<i32, i32>,
    pub my_cards: Vec<i32>,
    pub now_playing: i32,
    pub phase: i32,
    pub landlord_position: Option<i32>,
    pub score: u32,
    pub hidden_cards: Vec<i32>,
    pub last_play_position: Option<i32>,
    pub last_play: Vec<i32>,
    /// 西洋骨牌使用的类型化重连快照；其他游戏保持 `None`。
    #[serde(default)]
    pub dominoes: Option<WsDominoesReJoinResponse>,
}

/// 仅向本人返回占房冲突的游戏路由和房间名。
#[typeshare]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsOccupiedRoom {
    pub game: String,
    pub room: String,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsRequest<T> {
    pub route: i32,
    pub data: T,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsResponse<T> {
    /// 请求关联标识；旧服务端响应可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub route: i32,
    pub code: WsResponseCode,
    pub data: T,
}

/// SETTING 请求和响应的 payload。
/// 请求：{ current_configs: { key: value, ... } }
/// 响应（事件）：{ current_configs: { key: value, ... } }
#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsSettingPayload {
    pub current_configs: HashMap<String, i32>,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsSwapPositionPayload {
    pub a: usize,
    pub b: usize,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsWithoutDataRequest {
    pub route: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsWithoutDataResponse {
    /// 请求关联标识；旧服务端响应可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub route: i32,
    pub code: WsResponseCode,
}
