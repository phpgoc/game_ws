use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(crate) struct TurnToken {
    revision: u64,
    position: usize,
}

/// 计算线程只收到本人手牌和公开牌局信息。
pub(crate) struct AutomaticTurn {
    pub(crate) token: TurnToken,
    state: NiangniangStateEvent,
    intelligent: bool,
    #[cfg(feature = "official")]
    history: Vec<crate::ai_input::PublicTurn>,
}

impl AutomaticTurn {
    pub(crate) fn calculate(&self) -> NiangniangAction {
        #[cfg(feature = "official")]
        if self.intelligent {
            let observation = crate::ai_input::AiObservation {
                state: self.state.clone(),
                history: &self.history,
            };
            if let Some(action) = crate::ai::choose(&observation) {
                return action;
            }
        }
        self.fallback()
    }

    pub(crate) fn fallback(&self) -> NiangniangAction {
        choose_fallback(&self.state, self.intelligent)
    }

    pub(crate) fn accepts(&self, action: &NiangniangAction) -> bool {
        match action {
            NiangniangAction::Play { cards } => legal_play(
                cards,
                &self.state.hand,
                self.state.level_rank,
                &self.state.last_play_cards,
            ),
            NiangniangAction::Pass => self.state.last_play_position.is_some(),
            NiangniangAction::SetAuto { .. } => false,
        }
    }
}

impl Room {
    pub(crate) fn invalidate_automatic_turn(&mut self) {
        self.turn_revision = self.turn_revision.wrapping_add(1);
    }

    pub(crate) fn prepare_automatic_turn(&self) -> Option<AutomaticTurn> {
        let token = TurnToken {
            revision: self.turn_revision,
            position: self.current,
        };
        self.is_current_automatic_turn(token)
            .then(|| AutomaticTurn {
                token,
                state: self.state_for(self.current),
                intelligent: self.players[self.current].intelligent,
                #[cfg(feature = "official")]
                history: if self.players[self.current].intelligent {
                    self.history.clone()
                } else {
                    Vec::new()
                },
            })
    }

    pub(crate) fn is_current_automatic_turn(&self, token: TurnToken) -> bool {
        self.phase == NiangniangPhase::PLAY
            && self.current == token.position
            && self.turn_revision == token.revision
            && (self.players[self.current].away
                || self.players[self.current].automated
                || self.players[self.current].intelligent)
    }

    pub(crate) fn apply_automatic_action(
        &mut self,
        token: TurnToken,
        action: NiangniangAction,
    ) -> bool {
        self.is_current_automatic_turn(token) && self.apply_turn(token.position, action)
    }

    #[cfg(all(test, feature = "official"))]
    pub(crate) fn automatic_step(&mut self) -> bool {
        self.prepare_automatic_turn()
            .is_some_and(|turn| self.apply_automatic_action(turn.token, turn.calculate()))
    }
}

/// 普通托管与智能托管回退共享相同的公开观察。
pub(super) fn choose_fallback(state: &NiangniangStateEvent, intelligent: bool) -> NiangniangAction {
    let mut groups = BTreeMap::<i32, Vec<i32>>::new();
    for &card in &state.hand {
        groups
            .entry(strength(card, state.level_rank))
            .or_default()
            .push(card);
    }
    if let Some(owner) = state.last_play_position {
        let previous = &state.last_play_cards;
        let previous_strength = strength(previous[0], state.level_rank);
        if intelligent
            && owner % 2 == state.self_position % 2
            && !state.finish_order.contains(&owner)
        {
            // 能一次出完时优先出完，否则让队友继续领牌。
            if state.hand.len() == previous.len()
                && let Some(cards) = groups.values().find(|g| {
                    g.len() == previous.len()
                        && strength(g[0], state.level_rank) > previous_strength
                })
            {
                return NiangniangAction::Play {
                    cards: cards.clone(),
                };
            }
            return NiangniangAction::Pass;
        }
        let candidates = groups
            .iter()
            .filter(|(rank, cards)| **rank > previous_strength && cards.len() >= previous.len());
        let choice = if intelligent {
            candidates.min_by_key(|(rank, cards)| (cards.len() != previous.len(), **rank))
        } else {
            candidates.into_iter().next()
        };
        if let Some((_, cards)) = choice {
            return NiangniangAction::Play {
                cards: cards[..previous.len()].to_vec(),
            };
        }
        return NiangniangAction::Pass;
    }
    let cards = if intelligent {
        groups
            .iter()
            .min_by_key(|(rank, cards)| (std::cmp::Reverse(cards.len()), **rank))
            .unwrap()
            .1
    } else {
        groups.first_key_value().unwrap().1
    };
    NiangniangAction::Play {
        cards: cards.clone(),
    }
}
