use share_type_public::GameId;

pub const STANDARD_TEXAS: PokerVariant = PokerVariant {
    game_id: GameId::TEXAS_HOLD_EM,
    hole_cards: 2,
    open_hole_cards: 0,
    required_hole: None,
};

pub const OPEN_HOLD_EM: PokerVariant = PokerVariant {
    game_id: GameId::OPEN_HOLD_EM,
    hole_cards: 3,
    open_hole_cards: 1,
    required_hole: None,
};

pub const OMAHA_HOLD_EM: PokerVariant = PokerVariant {
    game_id: GameId::OMAHA_HOLD_EM,
    hole_cards: 4,
    open_hole_cards: 0,
    required_hole: Some(2),
};

pub const POKER_VARIANTS: [PokerVariant; 7] = [
    STANDARD_TEXAS,
    PokerVariant {
        game_id: GameId::BOTH_HOLD_EM,
        required_hole: Some(2),
        ..STANDARD_TEXAS
    },
    OPEN_HOLD_EM,
    PokerVariant {
        game_id: GameId::OPEN_ALL_HOLD_EM,
        required_hole: Some(3),
        ..OPEN_HOLD_EM
    },
    PokerVariant {
        game_id: GameId::FOUR_HOLD_EM,
        required_hole: None,
        ..OMAHA_HOLD_EM
    },
    OMAHA_HOLD_EM,
    PokerVariant {
        game_id: GameId::FOUR_ALL_HOLD_EM,
        required_hole: Some(4),
        ..OMAHA_HOLD_EM
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PokerVariant {
    pub game_id: GameId,
    pub hole_cards: usize,
    pub open_hole_cards: usize,
    pub required_hole: Option<usize>,
}

pub fn accepts_poker_game_id(game_id: GameId) -> bool {
    variant_for_game_id(game_id).is_some()
}

pub fn variant_for_game_id(game_id: GameId) -> Option<PokerVariant> {
    POKER_VARIANTS
        .iter()
        .copied()
        .find(|variant| variant.game_id == game_id)
}

impl PokerVariant {
    pub fn hidden_hole_cards(self) -> usize {
        self.hole_cards.saturating_sub(self.open_hole_cards)
    }

    pub fn public_hole_cards(self, cards: &[i32]) -> Vec<i32> {
        let hidden = self.hidden_hole_cards();
        cards.iter().copied().skip(hidden).collect()
    }
}
