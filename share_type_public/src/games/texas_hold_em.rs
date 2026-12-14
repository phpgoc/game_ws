use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::fmt::Display;
use typeshare::typeshare;

/// 人数取决于实际发出的底牌数，摊牌时选用的张数不影响牌堆。
pub fn holdem_capacity(game: crate::GameId, removed_ranks: i32) -> Option<usize> {
    use crate::GameId;
    let hole_cards = match game {
        GameId::TEXAS_HOLD_EM | GameId::BOTH_HOLD_EM => 2,
        GameId::OPEN_HOLD_EM | GameId::OPEN_ALL_HOLD_EM => 3,
        GameId::OMAHA_HOLD_EM | GameId::FOUR_HOLD_EM | GameId::FOUR_ALL_HOLD_EM => 4,
        _ => return None,
    };
    if !(0..=8).contains(&removed_ranks) {
        return None;
    }
    let deck = 52 - removed_ranks as usize * 4;
    Some(((deck - 5 - 3) / hole_cards).min(8))
}

pub const TEXAS_HOLD_EM_CARDS: [i32; 52] = {
    let mut cards = [0; 52];
    let mut i = 0;
    while i < 52 {
        cards[i] = (i + 1) as i32;
        i += 1;
    }
    cards
};

#[typeshare]
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[allow(non_camel_case_types)]
pub enum TexasHoldEmAction {
    FOLD = 1,
    CHECK = 2,
    CALL = 3,
    BET = 4,
    RAISE = 5,
    ALL_IN = 6,
}

#[typeshare]
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[allow(non_camel_case_types)]
pub enum TexasHoldEmAutoStrategy {
    CHECK_FOLD = 1,
    CHECK_CALL = 2,
}

#[typeshare]
#[repr(i8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
pub enum TexasHoldEmPhase {
    Start,
    PreFlop,
    Flop,
    Turn,
    River,
    Settlement,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmActionEvent {
    pub name: String,
    pub position: i32,
    pub action: TexasHoldEmAction,
    pub amount: i32,
    /// Total amount committed by this player on the current betting street.
    pub committed: i32,
    pub current_bet: i32,
    pub pot: i32,
    pub chips: i32,
    pub folded: bool,
    pub all_in: bool,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmAutoStrategyRequest {
    pub strategy: TexasHoldEmAutoStrategy,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmDealEvent {
    pub my_cards: Vec<i32>,
    pub open_cards: Vec<i32>,
    pub participant_positions: Vec<i32>,
    pub public_hole_cards: Vec<WsTexasHoldEmPublicHoleCards>,
    /// Complete public stack and blind-commitment state at the start of the hand.
    pub players: Vec<WsTexasHoldEmPlayerSnapshot>,
    pub dealer_position: i32,
    pub small_blind_position: i32,
    pub big_blind_position: i32,
    pub chips: i32,
    pub pot: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmPlayRequest {
    pub action: TexasHoldEmAction,
    #[serde(default)]
    pub amount: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmPublicCardsEvent {
    pub phase: TexasHoldEmPhase,
    pub cards: Vec<i32>,
    pub pot: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmPublicHoleCards {
    pub position: i32,
    pub cards: Vec<i32>,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmPlayerSnapshot {
    pub position: i32,
    pub name: String,
    pub chips: i32,
    pub committed: i32,
    pub folded: bool,
    pub all_in: bool,
    pub open_cards: Vec<i32>,
}

/// Complete table state sent to a player who joins or rejoins during an
/// active hand.  A late joiner receives the public state with empty
/// `my_cards` and `is_participating = false`; an original player reconnecting
/// to the same name and position receives their private cards.
#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmTableSnapshotEvent {
    pub self_position: i32,
    pub is_participating: bool,
    pub phase: TexasHoldEmPhase,
    pub public_cards: Vec<i32>,
    pub players: Vec<WsTexasHoldEmPlayerSnapshot>,
    pub my_cards: Vec<i32>,
    pub dealer_position: i32,
    pub small_blind_position: i32,
    pub big_blind_position: i32,
    pub current_position: i32,
    pub call_amount: i32,
    pub min_raise: i32,
    /// Whether the current player may reopen betting with a raise.
    pub can_raise: bool,
    pub current_bet: i32,
    pub pot: i32,
    pub turn_countdown: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmSettlementEvent {
    pub winners: Vec<i32>,
    pub pot: i32,
    pub public_cards: Vec<i32>,
    pub players: Vec<WsTexasHoldEmSettlementPlayer>,
    /// Seconds before the room accepts settings, roster changes, or a new hand.
    pub next_hand_countdown: i32,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmSettlementPlayer {
    pub position: i32,
    pub name: String,
    pub cards: Vec<i32>,
    pub open_cards: Vec<i32>,
    pub folded: bool,
    pub chips: i32,
    pub starting_chips: i32,
    pub chip_delta: i32,
    pub hand_rank: i32,
    pub hand_name: String,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsTexasHoldEmTurnEvent {
    pub position: i32,
    pub phase: TexasHoldEmPhase,
    pub call_amount: i32,
    pub min_raise: i32,
    /// Whether the current player may reopen betting with a raise.
    pub can_raise: bool,
    pub current_bet: i32,
    pub pot: i32,
    pub turn_countdown: i32,
}

impl Display for TexasHoldEmPhase {
    /// 将德州扑克牌局阶段转换为稳定的协议文本。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start => write!(f, "Start"),
            Self::PreFlop => write!(f, "PreFlop"),
            Self::Flop => write!(f, "Flop"),
            Self::Turn => write!(f, "Turn"),
            Self::River => write!(f, "River"),
            Self::Settlement => write!(f, "Settlement"),
        }
    }
}
