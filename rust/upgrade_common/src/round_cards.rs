use crate::{Card, Suit};

const IDENTITIES: usize = 55;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CardSet([u8; IDENTITIES]);

impl Default for CardSet {
    fn default() -> Self {
        Self([0; IDENTITIES])
    }
}

impl CardSet {
    fn set(&mut self, id: i32, present: bool) {
        if let Ok(card) = Card::try_from(id) {
            let copies = &mut self.0[card.identity() as usize];
            let bit = 1 << card.deck_index();
            if present {
                *copies |= bit;
            } else {
                *copies &= !bit;
            }
        }
    }

    fn contains(&self, id: i32) -> bool {
        Card::try_from(id)
            .is_ok_and(|card| self.0[card.identity() as usize] & (1 << card.deck_index()) != 0)
    }

    fn cards(&self) -> impl Iterator<Item = i32> + '_ {
        self.0.iter().copied().enumerate().flat_map(|(id, copies)| {
            (0..crate::MAX_DECK_COUNT)
                .filter(move |&deck| copies & (1 << deck) != 0)
                .map(move |deck| id as i32 + i32::from(deck) * crate::card::CARD_ID_STRIDE)
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FollowEvidence {
    void: bool,
    full: bool,
    count: u8,
}

/// 裁判要求跟牌者尽量满足的同门结构。只使用实际领出的牌型。
#[derive(Debug, Clone, Copy)]
pub enum FollowStructure {
    LargestGroup(usize),
    Pairs(usize),
}

/// 一局一份公开牌账。只接收规则牌堆与裁判已经接受的出牌、公开的甩牌结果。
/// 副本 ID 用于确认哪张亮牌已经打出；同牌面计数则在座位视角里计算。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundCards {
    remaining: CardSet,
    exposed: [CardSet; 4],
    hand_counts: [Option<usize>; 4],
    follow: [[FollowEvidence; 5]; 4],
    copy_caps: [[u8; IDENTITIES]; 4],
    showed_trump_on_short_follow: [bool; 4],
}

impl RoundCards {
    pub fn new(deck: impl IntoIterator<Item = i32>, hand_counts: [Option<usize>; 4]) -> Self {
        let mut remaining = CardSet::default();
        for id in deck {
            remaining.set(id, true);
        }
        Self {
            remaining,
            exposed: [CardSet::default(); 4],
            hand_counts,
            follow: [[FollowEvidence::default(); 5]; 4],
            copy_caps: [[crate::MAX_DECK_COUNT; IDENTITIES]; 4],
            showed_trump_on_short_follow: [false; 4],
        }
    }

    pub fn reveal(&mut self, seat: usize, cards: &[i32]) {
        if let Some(exposed) = self.exposed.get_mut(seat) {
            for &card in cards {
                exposed.set(card, true);
            }
        }
    }

    pub fn finish_bury(&mut self, dealer: usize, hand_counts: [Option<usize>; 4]) {
        self.hand_counts = hand_counts;
        if let Some(exposed) = self.exposed.get_mut(dealer) {
            // 庄家亮过的牌也可埋进底，不能从服务器的暗手判断留了哪张。
            *exposed = CardSet::default();
        }
    }

    pub fn record_play(
        &mut self,
        seat: usize,
        cards: &[i32],
        failed_throw: Option<&[i32]>,
        lead: Option<(Option<Suit>, usize, bool)>,
        group_of: impl Fn(i32) -> Option<Suit>,
    ) {
        let lead = lead.map(|(group, width, atomic)| {
            let required = if atomic { width } else { 1 };
            (group, width, FollowStructure::LargestGroup(required))
        });
        self.record_play_with_structure(seat, cards, failed_throw, lead, group_of);
    }

    pub fn record_play_with_structure(
        &mut self,
        seat: usize,
        cards: &[i32],
        failed_throw: Option<&[i32]>,
        lead: Option<(Option<Suit>, usize, FollowStructure)>,
        group_of: impl Fn(i32) -> Option<Suit>,
    ) {
        let Some(exposed) = self.exposed.get_mut(seat) else {
            return;
        };
        if let Some(count) = &mut self.hand_counts[seat] {
            *count = count.saturating_sub(cards.len());
        }
        for &id in failed_throw.into_iter().flatten() {
            exposed.set(id, true);
        }
        for &id in cards {
            self.remaining.set(id, false);
            exposed.set(id, false);
        }
        let caps = &mut self.copy_caps[seat];
        if let Some((group, _, requirement)) = lead
            && !matches!(
                requirement,
                FollowStructure::LargestGroup(0 | 1) | FollowStructure::Pairs(0)
            )
        {
            let mut matched = [0_u8; IDENTITIES];
            for &id in cards {
                if group_of(id) == group
                    && let Ok(card) = Card::try_from(id)
                {
                    matched[card.identity() as usize] += 1;
                }
            }
            requirement.limit_copies(caps, &matched, group, &group_of);
        }
        for &id in cards {
            if let Ok(card) = Card::try_from(id) {
                let cap = &mut caps[card.identity() as usize];
                *cap = cap.saturating_sub(1);
            }
        }
        let Some((group, width, _)) = lead else {
            return;
        };
        let key = group_key(group);
        let mut counts = [0; 5];
        for &card in cards {
            counts[group_key(group_of(card))] += 1;
        }
        let by_group = &mut self.follow[seat];
        if counts[key] < width {
            by_group[key].void = true;
            self.showed_trump_on_short_follow[seat] |= counts[0] > 0;
            for (index, count) in counts.into_iter().enumerate() {
                if index != key {
                    add_evidence(&mut by_group[index], count);
                }
            }
        } else {
            by_group[key].full = true;
            add_evidence(&mut by_group[key], counts[key]);
        }
    }

    /// 只在当前座位短暂叠加私有知识。底牌未知时，其副本仍留在自由库存。
    pub fn view(
        &self,
        viewer: usize,
        own: &[i32],
        known_bottom: Option<&[i32]>,
        bottom_width: usize,
    ) -> Option<RoundView<'_>> {
        let hand_size = self.hand_count(viewer)?;
        if hand_size != own.len() || known_bottom.is_some_and(|bottom| bottom.len() != bottom_width)
        {
            return None;
        }
        let mut hidden = self.remaining;
        for &id in own.iter().chain(known_bottom.unwrap_or_default()) {
            if !hidden.contains(id) {
                return None;
            }
            hidden.set(id, false);
        }
        if hidden.cards().count()
            != self.hand_counts.iter().flatten().sum::<usize>() - hand_size
                + if known_bottom.is_some() {
                    0
                } else {
                    bottom_width
                }
        {
            return None;
        }
        for seat in (0..4).filter(|&seat| seat != viewer) {
            for id in self.exposed_cards(seat) {
                if !hidden.contains(id) {
                    return None;
                }
                hidden.set(id, false);
            }
        }
        Some(RoundView {
            round: self,
            hidden,
            viewer,
        })
    }

    pub fn hand_count(&self, seat: usize) -> Option<usize> {
        self.hand_counts.get(seat).copied().flatten()
    }

    pub fn remaining_cards(&self) -> impl Iterator<Item = i32> + '_ {
        self.remaining.cards()
    }

    pub fn exposed_cards(&self, seat: usize) -> impl Iterator<Item = i32> + '_ {
        self.exposed.get(seat).into_iter().flat_map(CardSet::cards)
    }

    pub fn is_void(&self, seat: usize, group: Option<Suit>) -> bool {
        self.follow[seat][group_key(group)].void
    }

    pub fn followed_full(&self, seat: usize, group: Option<Suit>) -> bool {
        self.follow[seat][group_key(group)].full
    }

    pub fn follow_evidence(&self, seat: usize, group: Option<Suit>) -> u8 {
        self.follow[seat][group_key(group)].count
    }

    pub fn showed_trump_on_short_follow(&self, seat: usize) -> bool {
        self.showed_trump_on_short_follow[seat]
    }
}

impl FollowStructure {
    fn limit_copies(
        self,
        caps: &mut [u8; IDENTITIES],
        matched: &[u8; IDENTITIES],
        group: Option<Suit>,
        group_of: impl Fn(i32) -> Option<Suit>,
    ) {
        // 这里算出牌前的上界，随后 record_play_with_structure 会扣掉本次实出的副本。
        let largest = matched.iter().copied().max().unwrap_or(0);
        match self {
            Self::LargestGroup(required) if usize::from(largest) >= required => return,
            Self::Pairs(required)
                if matched.iter().map(|&n| usize::from(n / 2)).sum::<usize>() >= required =>
            {
                return;
            }
            _ => {}
        }
        for id in 1..IDENTITIES {
            if group_of(id as i32) == group {
                let limit = match self {
                    Self::LargestGroup(_) => largest,
                    // 对数不足时所有对子都已跟出。跟一对仍能留第三张，跟一张则不能再有同牌。
                    Self::Pairs(_) => matched[id] / 2 * 2 + 1,
                };
                caps[id] = caps[id].min(limit);
            }
        }
    }
}

pub struct RoundView<'a> {
    round: &'a RoundCards,
    hidden: CardSet,
    viewer: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bounds {
    pub min: usize,
    pub max: usize,
}

/// 逐席独立的可行范围；不同座位的上限不能拼起来，不同牌的上限也不能相加。
#[derive(Debug, PartialEq, Eq)]
pub struct SeatInventory {
    fixed: [usize; IDENTITIES],
    free: [usize; IDENTITIES],
    open: usize,
    total_free: usize,
}

impl RoundView<'_> {
    pub fn seat(
        &self,
        seat: usize,
        group_of: impl Fn(Card) -> Option<Suit>,
    ) -> Option<SeatInventory> {
        if seat == self.viewer {
            return None;
        }
        let mut fixed = [0; IDENTITIES];
        for id in self.round.exposed_cards(seat) {
            let card = Card::try_from(id).ok()?;
            if self.round.is_void(seat, group_of(card)) {
                return None;
            }
            fixed[card.identity() as usize] += 1;
        }
        let open = self
            .round
            .hand_count(seat)?
            .checked_sub(fixed.iter().sum())?;
        let mut free = [0; IDENTITIES];
        for id in self.hidden.cards() {
            let card = Card::try_from(id).ok()?;
            if !self.round.is_void(seat, group_of(card)) {
                free[card.identity() as usize] += 1;
            }
        }
        for id in 1..IDENTITIES {
            let cap = usize::from(self.round.copy_caps[seat][id]);
            free[id] = free[id].min(cap.checked_sub(fixed[id])?);
        }
        let total_free = free.iter().sum();
        (open <= total_free).then_some(SeatInventory {
            fixed,
            free,
            open,
            total_free,
        })
    }
}

impl SeatInventory {
    pub fn copies(&self, card: Card) -> Bounds {
        let id = card.identity() as usize;
        self.bounds(self.fixed[id], self.free[id])
    }

    pub fn matching(&self, predicate: impl Fn(Card) -> bool) -> Bounds {
        let mut fixed = 0;
        let mut free = 0;
        for id in 1..IDENTITIES {
            let card = Card::try_from(id as i32).expect("valid identity");
            if predicate(card) {
                fixed += self.fixed[id];
                free += self.free[id];
            }
        }
        self.bounds(fixed, free)
    }

    /// 是否至少能凑出一组同身份牌；分牌只检查单张和对子。
    pub fn multiplicity(&self, size: usize, predicate: impl Fn(Card) -> bool) -> Bounds {
        let mut result = Bounds::default();
        for id in 1..IDENTITIES {
            let card = Card::try_from(id as i32).expect("valid identity");
            if predicate(card) {
                let copies = self.copies(card);
                result.min = result.min.max(usize::from(copies.min >= size));
                result.max = result.max.max(usize::from(copies.max >= size));
            }
        }
        result
    }

    /// 调用者用本游戏裁判生成同门组和连续牌型；这里检查能否在同一席凑齐。
    pub fn may_hold(&self, cards: &[Card]) -> bool {
        let mut need = [0_u8; IDENTITIES];
        for card in cards {
            let count = &mut need[card.identity() as usize];
            *count = count.saturating_add(1);
        }
        self.may_hold_counts(&need)
    }

    /// 按标准牌面身份索引，同序列所需的所有身份共享该席的空位。
    pub fn may_hold_counts(&self, need: &[u8; IDENTITIES]) -> bool {
        let mut missing = 0;
        for (id, &count) in need.iter().enumerate() {
            let extra = usize::from(count).saturating_sub(self.fixed[id]);
            if extra > self.free[id] {
                return false;
            }
            missing += extra;
        }
        missing <= self.open
    }

    fn bounds(&self, fixed: usize, free: usize) -> Bounds {
        Bounds {
            min: fixed + self.open.saturating_sub(self.total_free - free),
            max: fixed + self.open.min(free),
        }
    }
}

fn add_evidence(evidence: &mut FollowEvidence, count: usize) {
    evidence.count = (usize::from(evidence.count) + count).min(3) as u8;
}

fn group_key(group: Option<Suit>) -> usize {
    group.map_or(0, |suit| suit as usize + 1)
}

#[cfg(test)]
mod tests;
