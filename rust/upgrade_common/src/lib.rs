//! “拖拉机”和“升级”共用的规则原语与公开牌账。
//!
//! 这个 crate 只承载两个产品语义完全相同的部分。具体牌型、甩牌失败
//! 回退、扣底倍率和升级结算由各自的 server crate 决定。

#![forbid(unsafe_code)]

mod card;
mod level;
mod round_cards;
mod score;
mod trump;

pub use card::{Card, CardDecodeError, Rank, Suit, largest_identity_group_size};
pub use level::{STANDARD_LEVEL_RANKS, level_rank_path, next_level_rank};
pub use round_cards::{Bounds, FollowStructure, RoundCards, RoundView, SeatInventory};
pub use score::{
    ScoreLevelError, ScoreOutcome, ScoreProgression, ScoreSide, next_four_player_dealer,
};
pub use trump::{card_is_trump, compact_plain_rank_position, trump_order_position};

/// 当前升级系游戏能够使用的最大牌副数。
pub const MAX_DECK_COUNT: u8 = 6;

#[cfg(test)]
mod tests;
