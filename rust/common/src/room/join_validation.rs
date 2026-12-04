use share_type_public::WsJoinRequest;

use super::{
    MAX_AVATAR_URL_BYTES, MAX_OFFICIAL_SESSION_ID_BYTES, MAX_PLAYER_NAME_BYTES, MAX_ROOM_KEY_BYTES,
};

/// 授权前和实际入房时共用字段边界；按 UTF-8 字节计数，不截断或规范化客户端输入。
pub(crate) fn is_valid(join: &WsJoinRequest) -> bool {
    !join.name.is_empty()
        && !join.password.is_empty()
        && join.name.len() <= MAX_PLAYER_NAME_BYTES
        && join.password.len() <= MAX_ROOM_KEY_BYTES
        && join.avatar_url.len() <= MAX_AVATAR_URL_BYTES
        && join.session_id.len() <= MAX_OFFICIAL_SESSION_ID_BYTES
}
