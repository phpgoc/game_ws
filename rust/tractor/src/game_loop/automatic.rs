use super::*;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use ws_common::CommonGameState;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Turn {
    phase: TractorPhase,
    round: i32,
    trick: i32,
    trick_plays: usize,
    trump: Option<TractorSuit>,
    position: usize,
    session: SessionId,
    control_revision: (u64, u64),
    native_ai: bool,
    takeover: bool,
    away: bool,
    disconnected: bool,
    member: bool,
    countdown: u32,
}

pub(super) struct Action {
    pub(super) trump: Option<TractorSuit>,
    pub(super) cards: Vec<i32>,
}

impl Turn {
    fn current(state: &TractorGameState, base: &CommonGameState) -> Option<Self> {
        if base.stop_requested || base.paused {
            return None;
        }
        let position = match state.phase {
            TractorPhase::Bury => state.dealer_position,
            TractorPhase::Play => state.current_position,
            _ => return None,
        };
        Some(Self {
            phase: state.phase,
            round: state.round_index,
            trick: state.trick_index,
            trick_plays: state.current_trick.len(),
            trump: state.rules.trump_suit,
            position,
            session: base.players.get(&position)?.0,
            control_revision: base.automatic_control_token(position),
            native_ai: base.is_ai_position(position),
            takeover: base.is_ai_takeover_position(position),
            away: base.is_away(position),
            disconnected: base.is_disconnected(position),
            member: base.is_member_position(position),
            countdown: base.turn_countdown,
        })
    }

    pub(super) fn capture(state: &TractorStateHandle) -> Option<Self> {
        let state = state.lock().unwrap();
        let base = state.base.lock().unwrap();
        Self::current(&state, &base)
    }

    pub(super) fn matches(self, state: &TractorStateHandle) -> bool {
        let state = state.lock().unwrap();
        let base = state.base.lock().unwrap();
        Self::current(&state, &base) == Some(self)
    }

    pub(super) fn calculate(self, mut state: TractorGameState) -> Option<Action> {
        let controlled = self.native_ai || self.takeover || self.member;
        let mut trump = None;
        let cards = match self.phase {
            TractorPhase::Bury => {
                if state.round_index > 0 && state.rules.trump_suit.is_none() {
                    let suit = state.preferred_dealer_trump_suit();
                    state.select_dealer_trump(self.position, suit).ok()?;
                    trump = Some(suit);
                }
                if controlled {
                    state
                        .choose_auto_bury()
                        .or_else(|| state.choose_timeout_bury())
                } else {
                    state.choose_timeout_bury()
                }
            }
            TractorPhase::Play if controlled => crate::ai::decide(&state, self.position),
            TractorPhase::Play => state.choose_away_play(self.position),
            _ => return None,
        }?;
        Some(Action { trump, cards })
    }
}

pub(super) fn prepare(
    state: &TractorStateHandle,
    configs: &HashMap<String, i32>,
) -> Option<(Turn, TractorGameState)> {
    let mut state = state.lock().unwrap();
    let base = state.base.lock().unwrap();
    let turn = Turn::current(&state, &base)?;
    // AI 接管仍须等庄家的完整埋牌时限。出牌中的断线座位使用较短时限。
    let waits_for_human = !turn.native_ai && (turn.phase == TractorPhase::Bury || !turn.takeover);
    if waits_for_human && turn.countdown > 0 {
        drop(base);
        let remaining = if turn.phase == TractorPhase::Play {
            turn.countdown.min(current_play_time(configs, &state))
        } else {
            turn.countdown
        };
        state.set_turn_countdown(remaining - 1);
        return None;
    }
    // 策略从副本读取牌局和座次，计算线程不持有线上房间或牌局的锁。
    let snapshot = state.copy_for_automatic_action(base.players.clone());
    Some((turn, snapshot))
}

pub(super) fn apply(
    room_key: &str,
    state: &TractorStateHandle,
    room: &RoomService,
    configs: &HashMap<String, i32>,
    turn: Turn,
    action: Option<Action>,
) -> Dispatch {
    let mut dispatch = Dispatch::default();
    let notify_away = {
        let state = state.lock().unwrap();
        let mut base = state.base.lock().unwrap();
        if Turn::current(&state, &base) != Some(turn) {
            return dispatch;
        }
        if turn.native_ai || turn.takeover {
            false
        } else {
            let became_away = base.mark_away(turn.position);
            let took_over = turn.member && base.mark_ai_takeover_position(turn.position);
            became_away || took_over
        }
    };
    if notify_away {
        room.broadcast(
            room_key,
            WsCode::AWAY as i32,
            away_position_event(state, turn.position),
            &mut dispatch,
        );
    }
    if turn.phase == TractorPhase::Bury {
        commit_auto_bury(room_key, room, state, configs, action, &mut dispatch);
    } else {
        commit_auto_play(room_key, room, state, configs, action, &mut dispatch);
    }
    dispatch
}

pub(super) fn calculation_slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| {
        let count = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 8);
        Arc::new(Semaphore::new(count))
    }))
}
