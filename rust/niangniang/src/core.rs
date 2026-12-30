use rand::seq::SliceRandom;
use share_type_public::games::niangniang::*;

mod automatic;
pub(crate) use automatic::{AutomaticTurn, TurnToken};

#[derive(Debug, Clone)]
struct Player {
    name: String,
    hand: Vec<i32>,
    connected: bool,
    away: bool,
    automated: bool,
    intelligent: bool,
    member: bool,
    prefer_ai: Option<bool>,
}

impl Player {
    fn prefers_ai(&self) -> bool {
        self.prefer_ai.unwrap_or(self.member)
    }
}
#[derive(Debug)]
pub(crate) struct Room {
    id: String,
    players: Vec<Player>,
    pub(crate) phase: NiangniangPhase,
    decks: i32,
    round: i32,
    dealer: usize,
    levels: [i32; 2],
    level: i32,
    current: usize,
    last: Option<(usize, Vec<i32>)>,
    passed: Vec<usize>,
    finished: Vec<usize>,
    tributes: Vec<NiangniangTribute>,
    result: Option<NiangniangRoundResult>,
    winner: Option<usize>,
    turn_revision: u64,
    #[cfg(feature = "official")]
    history: Vec<crate::ai_input::PublicTurn>,
}
pub(crate) fn rank(card: i32) -> i32 {
    let id = (card - 1).rem_euclid(54) + 1;
    if id == 53 {
        16
    } else if id == 54 {
        17
    } else {
        (id - 1) % 13 + 3
    }
}
fn strength(card: i32, level: i32) -> i32 {
    let r = rank(card);
    if r == level {
        16
    } else if r >= 16 {
        r + 1
    } else {
        r
    }
}

fn legal_play(cards: &[i32], hand: &[i32], level: i32, previous: &[i32]) -> bool {
    !cards.is_empty()
        && cards.iter().enumerate().all(|(i, card)| {
            hand.contains(card) && rank(*card) == rank(cards[0]) && !cards[..i].contains(card)
        })
        && (previous.is_empty()
            || (cards.len() == previous.len()
                && strength(cards[0], level) > strength(previous[0], level)))
}

/// 当前动作后的下一位和是否清空桌面。已走完的座位不再响应，盖牌重置过牌由调用方处理。
pub(crate) fn next_seat(
    player_count: usize,
    position: usize,
    owner: usize,
    finished: u8,
    passed: u8,
) -> (usize, bool) {
    let next = (1..=player_count)
        .map(|offset| (position + offset) % player_count)
        .find(|p| finished & (1 << p) == 0)
        .expect("at least one active player");
    let seats = (1 << player_count) - 1;
    let closed = next == owner || (finished | passed | (1 << owner)) & seats == seats;
    if !closed || finished & (1 << owner) == 0 {
        return (if closed { owner } else { next }, closed);
    }
    let partner = (2..player_count)
        .step_by(2)
        .map(|offset| (owner + offset) % player_count)
        .find(|p| finished & (1 << p) == 0);
    (partner.unwrap_or(next), true)
}

pub(crate) fn terminal_tribute(player_count: usize, order: &[usize]) -> Option<i32> {
    let [first, second, ..] = order else {
        return None;
    };
    let team = first % 2;
    if player_count == DEFAULT_PLAYER_COUNT {
        if second % 2 == team {
            return Some(2);
        }
        return order.get(2).map(|third| i32::from(third % 2 == team));
    }
    if second % 2 == team {
        return order
            .get(2)
            .map(|third| if third % 2 == team { 3 } else { 2 });
    }
    order.get(4).map(|fifth| i32::from(fifth % 2 == team))
}

fn seat_mask(seats: &[usize]) -> u8 {
    seats.iter().fold(0, |mask, &seat| mask | (1 << seat))
}

impl Room {
    pub(crate) fn new<R: rand::Rng + ?Sized>(
        id: String,
        names: impl IntoIterator<Item = String>,
        decks: i32,
        rng: &mut R,
    ) -> Self {
        let players: Vec<_> = names
            .into_iter()
            .map(|name| Player {
                name,
                hand: Vec::new(),
                connected: true,
                away: false,
                automated: false,
                intelligent: false,
                member: false,
                prefer_ai: None,
            })
            .collect();
        assert!(valid_player_count(players.len()));
        let mut room = Self {
            id,
            players,
            phase: NiangniangPhase::PLAY,
            decks: decks.clamp(MIN_DECK_COUNT, MAX_DECK_COUNT),
            round: 0,
            dealer: 0,
            levels: [3, 3],
            level: 3,
            current: 0,
            last: None,
            passed: Vec::new(),
            finished: Vec::new(),
            tributes: Vec::new(),
            result: None,
            winner: None,
            turn_revision: 0,
            #[cfg(feature = "official")]
            history: Vec::new(),
        };
        room.deal(rng);
        room
    }
    pub(crate) fn player_count(&self) -> usize {
        self.players.len()
    }

    fn deal<R: rand::Rng + ?Sized>(&mut self, rng: &mut R) {
        self.invalidate_automatic_turn();
        self.round += 1;
        self.level = self.levels[self.dealer % 2];
        self.current = self.dealer;
        self.phase = NiangniangPhase::PLAY;
        self.last = None;
        self.passed.clear();
        self.finished.clear();
        self.tributes.clear();
        #[cfg(feature = "official")]
        self.history.clear();
        for player in &mut self.players {
            player.hand.clear();
        }
        let mut cards: Vec<i32> = (1..=CARDS_PER_DECK * self.decks).collect();
        cards.shuffle(rng);
        let count = self.player_count();
        for (i, card) in cards.into_iter().enumerate() {
            self.players[(self.dealer + i) % count].hand.push(card);
        }
        // 每组贡牌在换牌前取极值，各组涉及的座位互不重叠。
        let tribute_count = self.result.as_ref().map_or(0, |r| r.tribute_count);
        for index in 0..tribute_count {
            let to = (self.dealer + index as usize * 2) % count;
            let from = (to + count - 1) % count;
            let tribute = *self.players[from]
                .hand
                .iter()
                .max_by_key(|c| (strength(**c, self.level), **c))
                .unwrap();
            let returned = *self.players[to]
                .hand
                .iter()
                .min_by_key(|c| (strength(**c, self.level), **c))
                .unwrap();
            self.players[from].hand.retain(|c| *c != tribute);
            self.players[to].hand.retain(|c| *c != returned);
            self.players[from].hand.push(returned);
            self.players[to].hand.push(tribute);
            self.tributes.push(NiangniangTribute {
                from_position: from as i32,
                to_position: to as i32,
                tribute_card: tribute,
                return_card: returned,
            });
        }
        for player in &mut self.players {
            player.hand.sort_by_key(|c| (strength(*c, self.level), *c));
        }
    }
    pub(crate) fn next_round<R: rand::Rng + ?Sized>(&mut self, rng: &mut R) -> bool {
        if self.phase != NiangniangPhase::ROUND_OVER {
            return false;
        }
        self.dealer = self.result.as_ref().unwrap().next_dealer_position as usize;
        self.deal(rng);
        true
    }
    pub(crate) fn playing_position(&self) -> Option<usize> {
        (self.phase == NiangniangPhase::PLAY).then_some(self.current)
    }

    pub(crate) fn sync_presence(&mut self, common: &ws_common::CommonGameState) -> bool {
        let mut changed = false;
        for (p, player) in self.players.iter_mut().enumerate() {
            let connected = common.players.contains_key(&p) && !common.is_disconnected(p);
            let away = common.is_away(p) || !connected;
            let member = cfg!(feature = "official") && common.is_member_position(p);
            changed |= player.member != member;
            player.member = member;
            let automated = cfg!(feature = "official")
                && (common.is_ai_position(p) || common.is_ai_takeover_position(p));
            let intelligent = cfg!(feature = "official")
                && (common.is_ai_position(p)
                    || (common.is_ai_takeover_position(p) && player.prefers_ai()));
            changed |= (
                player.connected,
                player.away,
                player.automated,
                player.intelligent,
            ) != (connected, away, automated, intelligent);
            player.connected = connected;
            player.away = away;
            player.automated = automated;
            player.intelligent = intelligent;
        }
        if changed {
            self.invalidate_automatic_turn();
        }
        changed
    }
    pub(crate) fn apply(&mut self, p: usize, action: NiangniangAction) -> bool {
        if let NiangniangAction::SetAuto { intelligent } = action {
            if p >= self.player_count() || !cfg!(feature = "official") {
                return false;
            }
            if self.players[p].prefer_ai != Some(intelligent) {
                self.players[p].prefer_ai = Some(intelligent);
                self.invalidate_automatic_turn();
            }
            return true;
        }
        if p >= self.player_count()
            || self.players[p].away
            || self.players[p].automated
            || self.players[p].intelligent
        {
            return false;
        }
        self.apply_turn(p, action)
    }
    fn apply_turn(&mut self, p: usize, action: NiangniangAction) -> bool {
        if self.phase != NiangniangPhase::PLAY || p != self.current || self.finished.contains(&p) {
            return false;
        }
        match action {
            NiangniangAction::Play { cards } => {
                let previous = self
                    .last
                    .as_ref()
                    .map_or(&[][..], |(_, cards)| cards.as_slice());
                if !legal_play(&cards, &self.players[p].hand, self.level, previous) {
                    return false;
                }
                self.invalidate_automatic_turn();
                #[cfg(feature = "official")]
                self.history.push(crate::ai_input::PublicTurn::Play {
                    position: p,
                    cards: cards.clone(),
                });
                self.players[p].hand.retain(|c| !cards.contains(c));
                self.last = Some((p, cards));
                self.passed.clear();
                if self.players[p].hand.is_empty() {
                    self.finished.push(p);
                    if self.finish_round() {
                        return true;
                    }
                }
            }
            NiangniangAction::SetAuto { .. } => return false,
            NiangniangAction::Pass => {
                if self.last.is_none() {
                    return false;
                }
                self.invalidate_automatic_turn();
                self.passed.push(p);
                #[cfg(feature = "official")]
                self.history
                    .push(crate::ai_input::PublicTurn::Pass { position: p });
            }
        }
        self.advance_turn(p);
        true
    }
    fn advance_turn(&mut self, p: usize) {
        let owner = self.last.as_ref().unwrap().0;
        let (next, closed) = next_seat(
            self.player_count(),
            p,
            owner,
            seat_mask(&self.finished),
            seat_mask(&self.passed),
        );
        self.current = next;
        if closed {
            self.last = None;
            self.passed.clear();
        }
    }
    fn finish_round(&mut self) -> bool {
        let count = self.player_count();
        let Some(tribute_count) = terminal_tribute(count, &self.finished) else {
            return false;
        };
        let first = self.finished[0];
        // 四人原规则只在队友垫底时补全名次。六人有效第四名确定时也只剩一人。
        if self.finished.len() == count - 1
            && (count == MAX_PLAYER_COUNT || tribute_count == 0)
            && let Some(last) = (0..count).find(|seat| !self.finished.contains(seat))
        {
            self.finished.push(last);
        }
        let dealer_won = first % 2 == self.dealer % 2;
        let advanced = if dealer_won { tribute_count } else { 0 };
        if dealer_won && self.level == 14 && advanced > 0 {
            self.winner = Some(first % 2);
            self.phase = NiangniangPhase::MATCH_OVER;
        } else {
            if dealer_won {
                self.levels[first % 2] = (self.level + advanced).min(14);
            }
            self.phase = NiangniangPhase::ROUND_OVER;
        }
        self.result = Some(NiangniangRoundResult {
            winning_team: (first % 2) as i32,
            dealer_won,
            advanced,
            tribute_count,
            next_dealer_position: ((self.dealer + if dealer_won { 2 } else { 1 }) % count) as i32,
            finish_order: self.finished.iter().map(|p| *p as i32).collect(),
        });
        true
    }
    #[cfg(test)]
    fn choose(&self, p: usize, intelligent: bool) -> NiangniangAction {
        #[cfg(feature = "official")]
        if intelligent {
            let observation = self.ai_observation(p);
            if let Some(action) = crate::ai::choose(&observation) {
                return action;
            }
        }
        automatic::choose_fallback(&self.state_for(p), intelligent)
    }
    #[cfg(all(test, feature = "official"))]
    fn ai_observation(&self, p: usize) -> crate::ai_input::AiObservation<'_> {
        crate::ai_input::AiObservation {
            state: self.state_for(p),
            history: &self.history,
        }
    }
    pub(crate) fn state_for(&self, p: usize) -> NiangniangStateEvent {
        NiangniangStateEvent {
            match_id: self.id.clone(),
            self_position: p as i32,
            phase: self.phase,
            round_number: self.round,
            deck_count: self.decks,
            dealer_position: self.dealer as i32,
            team_levels: self.levels.to_vec(),
            level_rank: self.level,
            current_position: self.current as i32,
            players: self
                .players
                .iter()
                .enumerate()
                .map(|(p, player)| NiangniangPlayerView {
                    position: p as i32,
                    name: player.name.clone(),
                    card_count: player.hand.len() as i32,
                    connected: player.connected,
                    away: player.away,
                })
                .collect(),
            auto_intelligent: self.players[p].prefers_ai(),
            hand: self.players[p].hand.clone(),
            last_play_position: self.last.as_ref().map(|(p, _)| *p as i32),
            last_play_cards: self
                .last
                .as_ref()
                .map_or_else(Vec::new, |(_, cards)| cards.clone()),
            passed_positions: self.passed.iter().map(|p| *p as i32).collect(),
            finish_order: self.finished.iter().map(|p| *p as i32).collect(),
            tributes: self.tributes.clone(),
            round_result: self.result.clone(),
            match_winner: self.winner.map(|t| t as i32),
        }
    }
}
#[cfg(test)]
mod tests;
