use serde_repr::{Deserialize_repr, Serialize_repr};
use typeshare::typeshare;

#[typeshare]
#[repr(i32)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[allow(non_camel_case_types)]
pub enum GameId {
    #[default]
    ALL = 0,
    LANDLORD = 1,
    SHENYANG_MAHJONG = 2,
    TEXAS_HOLD_EM = 3,
    TRACTOR = 4,
    OPEN_HOLD_EM = 5,
    OMAHA_HOLD_EM = 7,
    /// 官方 P2P TURN 中继的会员权益，不对应某个自建 WS 游戏。
    P2P = 9,
    /// 多副牌“升级”游戏，与强调拖拉机牌型的 `TRACTOR` 独立。
    UPGRADE = 10,
    /// 参考《世界游戏大全 51》规则、支持 3-4 人的西洋骨牌。
    DOMINOES = 11,
    /// 隐藏身份、三人各 18 张牌且发牌后直接出牌的官方游戏。
    WHO_IS_LANDLORD = 12,
    /// 娘娘升级四人官方游戏。
    NIANGNIANG = 13,
    // 原短牌编号 6 停用，避免旧客户端误入其他玩法。
    BOTH_HOLD_EM = 14,
    OPEN_ALL_HOLD_EM = 15,
    FOUR_HOLD_EM = 16,
    FOUR_ALL_HOLD_EM = 17,
}

impl From<GameId> for i32 {
    /// 将游戏枚举转换为协议与存储使用的整数编号。
    fn from(value: GameId) -> Self {
        value as i32
    }
}

impl TryFrom<i32> for GameId {
    type Error = ();

    /// 从整数编号解析已定义的游戏枚举。
    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::ALL),
            1 => Ok(Self::LANDLORD),
            2 => Ok(Self::SHENYANG_MAHJONG),
            3 => Ok(Self::TEXAS_HOLD_EM),
            4 => Ok(Self::TRACTOR),
            5 => Ok(Self::OPEN_HOLD_EM),
            7 => Ok(Self::OMAHA_HOLD_EM),
            9 => Ok(Self::P2P),
            10 => Ok(Self::UPGRADE),
            11 => Ok(Self::DOMINOES),
            12 => Ok(Self::WHO_IS_LANDLORD),
            13 => Ok(Self::NIANGNIANG),
            14 => Ok(Self::BOTH_HOLD_EM),
            15 => Ok(Self::OPEN_ALL_HOLD_EM),
            16 => Ok(Self::FOUR_HOLD_EM),
            17 => Ok(Self::FOUR_ALL_HOLD_EM),
            _ => Err(()),
        }
    }
}

#[cfg(test)]
#[path = "const/tests.rs"]
mod tests;

#[typeshare]
#[repr(i32)]
#[derive(Debug, Clone, Copy, Serialize_repr, Deserialize_repr)]
#[allow(non_camel_case_types)]
pub enum Routes {
    JOIN = 2,
    QUIT = 3,
    MESSAGE = 4,
    PAUSE = 5,
    RESUME = 6,
    DISBAND = 7,
    SETTING = 8,
    START = 10,
    AWAY = 12,
    BACK = 13,
    SWAP = 14,
    ADD_AI = 15,
    AUTO_STRATEGY = 16,
    REMOVE_AI = 17,

    DEAL = 20,
    PLAY = 21,

    SHOW_HIDDEN_CARDS = 30,

    CALL_LANDLORD = 1001,
}

#[typeshare]
#[repr(i32)]
#[derive(Debug, Clone, Copy, Serialize_repr, Deserialize_repr)]
#[allow(non_camel_case_types)]
pub enum WsCode {
    JOIN = 2,
    QUIT = 3,
    MESSAGE = 4,
    PAUSE = 5,
    RESUME = 6,
    DISBAND = 7,
    SETTING = 8,
    START = 10,
    GAME_OVER = 11,
    AWAY = 12,
    BACK = 13,
    SWAP = 14,

    DEAL = 20,
    PLAY = 21,
    DEAL_OPEN_CARDS = 24,
    DEAL_FACE_DOWN_CARDS = 25,
    CHANGE_DEAL = 26,
    CHANGE_PHASE = 27,
    TABLE_SNAPSHOT = 28,

    SHOW_HIDDEN_CARDS = 30,

    CALL_LANDLORD = 1001,
    CLAIM_WINDOW = 2001,
}

#[typeshare]
#[repr(i32)]
#[derive(Debug, Clone, Copy, Serialize_repr, Deserialize_repr)]
#[allow(non_camel_case_types)]
pub enum WsResponseCode {
    OK = 0,
    JOINED = 201,
    ERROR_FORMAT = 400,
    NOT_LOGIN = 401,
    WRONG_GAME = 402,
    NO_PERMISSION = 403,
    ROOM_FULL = 409,
    NOT_IN_RANGE = 410,
    ROOM_OCCUPIED = 411,
}

/// 从服务端判定连接断开起，所有游戏保留两分钟重连时间。
pub const ROOM_RECONNECT_GRACE: std::time::Duration = std::time::Duration::from_secs(120);
