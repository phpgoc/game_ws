//! 德州扑克运行态：街道、下注、底池和玩家筹码。

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use rand::seq::SliceRandom;
use share_type_public::TexasHoldEmPhase;
use ws_common::{CommonGameState, GameState};

use crate::{
    hand_evaluator::{EvaluatedHand, evaluate_best, evaluate_omaha},
    poker_variant::{PokerHandRule, PokerVariant, STANDARD_TEXAS},
};

#[derive(Debug)]
pub struct HoldemGameState {
    /// 牌局循环独占的可变状态，广播前会根据座位过滤底牌。
    pub base: Arc<Mutex<CommonGameState>>,
    pub variant: PokerVariant,
    pub phase: TexasHoldEmPhase,
    pub settlement_round: i32,
    /// Seconds to keep the settlement view visible before the next hand.
    pub settlement_countdown: u32,
    pub deck: Vec<i32>,
    pub public_cards: Vec<i32>,
    /// Players dealt into the current hand.  The room roster may grow while
    /// this hand is running, so all betting/settlement logic must use this
    /// frozen identity snapshot instead of `base.players`.
    pub hand_players: HashMap<usize, String>,
    pub hands: HashMap<usize, Vec<i32>>,
    pub chips: HashMap<usize, i32>,
    /// Bankroll at the start of this hand, used for per-hand score reporting.
    pub starting_chips: HashMap<usize, i32>,
    /// Total amount each player committed during the hand. Unlike
    /// `round_bets`, this is not cleared when the flop/turn/river is dealt;
    /// settlement uses it to build main and side pots.
    pub contributions: HashMap<usize, i32>,
    pub round_bets: HashMap<usize, i32>,
    pub folded: HashSet<usize>,
    pub all_in: HashSet<usize>,
    pub acted: HashSet<usize>,
    pub dealer_position: usize,
    pub small_blind_position: usize,
    pub big_blind_position: usize,
    pub current_position: usize,
    pub current_bet: i32,
    pub min_raise: i32,
    pub pot: i32,
    pub initial_chips: i32,
    pub small_blind: i32,
    pub big_blind: i32,
}

pub type HoldemStateHandle = Arc<Mutex<HoldemGameState>>;

impl HoldemGameState {
    pub fn active_not_folded_positions(&self) -> Vec<usize> {
        self.active_positions()
            .into_iter()
            .filter(|position| !self.folded.contains(position))
            .collect()
    }

    pub fn active_positions(&self) -> Vec<usize> {
        let mut positions: Vec<_> = if self.hand_players.is_empty() {
            self.base.lock().unwrap().players.keys().copied().collect()
        } else {
            self.hand_players.keys().copied().collect()
        };
        positions.sort_unstable();
        positions
    }

    pub fn is_hand_player(&self, position: usize, name: &str) -> bool {
        self.hand_players
            .get(&position)
            .is_some_and(|hand_name| hand_name == name)
    }

    /// Transfer a disconnected current-hand seat to the room member that
    /// replaced it. Returns whether the frozen hand identity changed.
    pub fn replace_hand_player(&mut self, position: usize, name: &str) -> bool {
        let Some(hand_name) = self.hand_players.get_mut(&position) else {
            return false;
        };
        if hand_name == name {
            return false;
        }
        name.clone_into(hand_name);
        true
    }

    pub fn bet_of(&self, position: usize) -> i32 {
        self.round_bets.get(&position).copied().unwrap_or_default()
    }

    fn can_act(&self, position: usize) -> bool {
        !self.folded.contains(&position) && !self.all_in.contains(&position)
    }

    fn has_betting_opponent(&self, position: usize) -> bool {
        self.active_positions()
            .into_iter()
            .any(|other| other != position && self.can_act(other))
    }

    pub fn call_amount(&self, position: usize) -> i32 {
        let target = if self.has_betting_opponent(position) {
            self.current_bet
        } else {
            // No side betting is possible. Match only what a live opponent
            // actually posted, even when an all-in blind was short.
            self.active_not_folded_positions()
                .into_iter()
                .filter(|other| *other != position)
                .map(|other| self.bet_of(other))
                .max()
                .unwrap_or(0)
        };
        (target - self.bet_of(position)).max(0)
    }

    /// An insufficient all-in raise does not reopen betting for a player who
    /// already called or bet after the last full raise. A player who checked
    /// may still raise a later opening all-in, and multiple short all-ins may
    /// cumulatively reach a full raise and reopen action.
    pub fn can_raise(&self, position: usize) -> bool {
        self.can_act(position)
            && self.has_betting_opponent(position)
            && (!self.acted.contains(&position)
                || (self.bet_of(position) == 0 && self.current_bet > 0)
                || self.current_bet - self.bet_of(position) >= self.min_raise)
    }

    pub fn chip_count(&self, position: usize) -> i32 {
        self.chips.get(&position).copied().unwrap_or_default()
    }

    pub fn commit(&mut self, position: usize, amount: i32) -> i32 {
        let available = self.chip_count(position);
        let paid = amount.max(0).min(available);
        if paid == 0 {
            return 0;
        }
        *self.chips.entry(position).or_default() -= paid;
        *self.round_bets.entry(position).or_default() += paid;
        *self.contributions.entry(position).or_default() += paid;
        self.pot += paid;
        if self.chip_count(position) == 0 {
            self.all_in.insert(position);
        }
        paid
    }

    pub fn deal_new_hand(
        &mut self,
        initial_chips: i32,
        small_blind: i32,
        big_blind: i32,
        dealer_position: usize,
        starting_chips: &HashMap<usize, i32>,
    ) -> Result<(), &'static str> {
        let (positions, names) = {
            let base = self.base.lock().unwrap();
            let mut players: Vec<_> = base.players.keys().copied().collect();
            players.sort_unstable();
            let names = players
                .iter()
                .filter_map(|position| {
                    base.players
                        .get(position)
                        .map(|(_, name)| (*position, name.clone()))
                })
                .collect();
            (players, names)
        };
        if !(2..=8).contains(&positions.len()) {
            return Err("Holdem requires 2-8 players");
        }
        self.hand_players = names;
        self.settlement_round = self.settlement_round.saturating_add(1);
        self.phase = TexasHoldEmPhase::PreFlop;
        self.deck = (1..=52)
            .filter(|card| crate::hand_evaluator::card_rank(*card) >= self.variant.min_card)
            .collect();
        self.deck.shuffle(&mut rand::rng());
        self.public_cards.clear();
        self.hands.clear();
        self.chips.clear();
        self.starting_chips.clear();
        self.contributions.clear();
        self.round_bets.clear();
        self.folded.clear();
        self.all_in.clear();
        self.acted.clear();
        self.pot = 0;
        self.current_bet = big_blind;
        self.min_raise = big_blind;
        self.initial_chips = initial_chips;
        self.small_blind = small_blind;
        self.big_blind = big_blind;
        self.dealer_position = if positions.contains(&dealer_position) {
            dealer_position
        } else {
            positions[0]
        };
        if positions.len() == 2 {
            // Heads-up uses the button as the small blind. The button acts
            // first before the flop and last on every later street.
            self.small_blind_position = self.dealer_position;
            self.big_blind_position = self
                .next_position(self.dealer_position)
                .unwrap_or(self.dealer_position);
        } else {
            self.small_blind_position = self
                .next_position(self.dealer_position)
                .unwrap_or(positions[0]);
            self.big_blind_position = self
                .next_position(self.small_blind_position)
                .unwrap_or(self.small_blind_position);
        }

        for position in &positions {
            let chips = starting_chips
                .get(position)
                .copied()
                .unwrap_or(initial_chips)
                .max(0);
            self.chips.insert(*position, chips);
            self.starting_chips.insert(*position, chips);
            self.contributions.insert(*position, 0);
            self.round_bets.insert(*position, 0);
            let mut cards = Vec::with_capacity(self.variant.hole_cards);
            for _ in 0..self.variant.hole_cards {
                cards.push(self.deck.pop().ok_or("deck exhausted")?);
            }
            self.hands.insert(*position, cards);
        }

        self.commit(self.small_blind_position, small_blind);
        self.commit(self.big_blind_position, big_blind);
        self.current_position = self
            .next_action_position(self.big_blind_position)
            .unwrap_or(self.big_blind_position);
        Ok(())
    }

    pub fn evaluated_hand(&self, position: usize) -> Option<EvaluatedHand> {
        let hole_cards = self.hands.get(&position)?;
        match self.variant.hand_rule {
            PokerHandRule::BestFiveAny => {
                let mut cards = hole_cards.clone();
                cards.extend(self.public_cards.iter().copied());
                evaluate_best(&cards)
            }
            PokerHandRule::ShortDeckBestFiveAny => {
                let mut cards = hole_cards.clone();
                cards.extend(self.public_cards.iter().copied());
                crate::hand_evaluator::evaluate_short_deck_best(&cards)
            }
            PokerHandRule::OmahaTwoHoleThreeBoard => evaluate_omaha(hole_cards, &self.public_cards),
        }
    }

    pub fn from_common(base: Arc<Mutex<CommonGameState>>) -> Self {
        Self::from_common_with_variant(base, STANDARD_TEXAS)
    }

    pub fn from_common_with_variant(
        base: Arc<Mutex<CommonGameState>>,
        variant: PokerVariant,
    ) -> Self {
        Self {
            base,
            variant,
            phase: TexasHoldEmPhase::Start,
            settlement_round: 0,
            settlement_countdown: 0,
            deck: Vec::new(),
            public_cards: Vec::new(),
            hand_players: HashMap::new(),
            hands: HashMap::new(),
            chips: HashMap::new(),
            starting_chips: HashMap::new(),
            contributions: HashMap::new(),
            round_bets: HashMap::new(),
            folded: HashSet::new(),
            all_in: HashSet::new(),
            acted: HashSet::new(),
            dealer_position: 0,
            small_blind_position: 0,
            big_blind_position: 0,
            current_position: 0,
            current_bet: 0,
            min_raise: 0,
            pot: 0,
            initial_chips: 1000,
            small_blind: 5,
            big_blind: 10,
        }
    }

    pub fn is_hand_over_by_folds(&self) -> bool {
        self.active_not_folded_positions().len() <= 1
    }

    pub fn is_round_complete(&self) -> bool {
        let positions = self.active_positions();
        let mut able_to_act = positions.iter().copied().filter(|p| self.can_act(*p));
        let Some(first) = able_to_act.next() else {
            return true;
        };
        if able_to_act.next().is_none() {
            // The sole remaining stack must still be allowed to call or fold.
            return self.call_amount(first) == 0;
        }
        positions.into_iter().all(|position| {
            !self.can_act(position)
                || (self.acted.contains(&position) && self.bet_of(position) == self.current_bet)
        })
    }

    pub fn next_action_position(&self, from: usize) -> Option<usize> {
        let positions = self.active_positions();
        let start = positions.iter().position(|position| *position == from)?;
        for offset in 1..=positions.len() {
            let candidate = positions[(start + offset) % positions.len()];
            if self.can_act(candidate) {
                return Some(candidate);
            }
        }
        None
    }

    pub fn next_position(&self, from: usize) -> Option<usize> {
        let positions = self.active_positions();
        let start = positions.iter().position(|position| *position == from)?;
        Some(positions[(start + 1) % positions.len()])
    }

    pub fn player_name(&self, position: usize) -> String {
        self.hand_players
            .get(&position)
            .cloned()
            .unwrap_or_else(|| self.base.lock().unwrap().player_name(position))
    }

    pub fn reveal_next_phase(&mut self) -> TexasHoldEmPhase {
        self.round_bets.clear();
        self.acted.clear();
        self.current_bet = 0;
        self.min_raise = self.big_blind;
        self.phase = match self.phase {
            TexasHoldEmPhase::PreFlop => {
                // Standard Hold'em burns one card before exposing each
                // community-card street.
                let _ = self.deck.pop();
                for _ in 0..3 {
                    if let Some(card) = self.deck.pop() {
                        self.public_cards.push(card);
                    }
                }
                TexasHoldEmPhase::Flop
            }
            TexasHoldEmPhase::Flop => {
                let _ = self.deck.pop();
                if let Some(card) = self.deck.pop() {
                    self.public_cards.push(card);
                }
                TexasHoldEmPhase::Turn
            }
            TexasHoldEmPhase::Turn => {
                let _ = self.deck.pop();
                if let Some(card) = self.deck.pop() {
                    self.public_cards.push(card);
                }
                TexasHoldEmPhase::River
            }
            TexasHoldEmPhase::River => TexasHoldEmPhase::Settlement,
            other => other,
        };
        if self.phase != TexasHoldEmPhase::Settlement {
            self.current_position = self
                .next_action_position(self.dealer_position)
                .unwrap_or(self.dealer_position);
        }
        self.phase
    }

    pub fn set_action_received(&mut self, received: bool) {
        self.base.lock().unwrap().action_received = received;
    }

    pub fn set_turn_countdown(&mut self, countdown: u32) {
        self.base.lock().unwrap().turn_countdown = countdown;
    }

    pub fn turn_countdown(&self) -> u32 {
        self.base.lock().unwrap().turn_countdown
    }
}

impl GameState for HoldemGameState {
    fn can_accept_players(&self) -> bool {
        false
    }

    fn shared_common_state(&self) -> Arc<Mutex<CommonGameState>> {
        Arc::clone(&self.base)
    }
}

#[cfg(test)]
#[path = "game_state/coverage_tests.rs"]
mod coverage_tests;
