//! 房间服务和游戏 handler 之间共享的消息模型。

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Weak;

use serde::Serialize;

use serde_json::Value;
use share_type_public::{CommonEvent, GameParam, WsRequest, WsWithoutDataResponse, ws::WsResponse};

use crate::GameSettings;

pub type ClientRequest = WsRequest<Value>;

/// 用于服务端缓存的房间实例标识，持有它不会延长房间生命周期。
#[derive(Clone, Debug)]
pub struct RoomIdentity(pub(super) Weak<()>);

impl RoomIdentity {
    pub fn is_live(&self) -> bool {
        self.0.strong_count() != 0
    }
}

impl PartialEq for RoomIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for RoomIdentity {}

impl Hash for RoomIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(self.0.as_ptr(), state);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Delivery {
    /// 目标 session；None 表示广播给当前房间的所有连接。
    pub recipient: SessionId,
    pub payload: OutboundPayload,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Dispatch {
    /// 一个请求可能产生多条事件，先收集再由 runtime 统一发送。
    pub messages: Vec<Delivery>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum OutboundPayload {
    /// 给客户端的请求响应或房间事件。
    Response(RequestResponse),
    Event(CommonEvent<Value>),
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum RequestResponse {
    /// handler 对请求的最终结果，事件仍通过 `Dispatch` 单独返回。
    WithoutData(WsWithoutDataResponse),
    WithData(WsResponse<Value>),
}

pub type SessionId = u64;
pub type SettingsBuilderResult = (GameSettings, HashMap<String, GameParam>);
