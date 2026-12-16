use super::*;
use crate::state::BuryPlan;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use upgrade_common::Suit;
use ws_common::CommonGameState;

pub(super) enum Action {
    Bury(BuryPlan),
    Play(Vec<i32>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Turn {
    phase: UpgradePhase,
    round_index: i32,
    plays: usize,
    trump: Option<Suit>,
    position: usize,
    session: SessionId,
    control_revision: (u64, u64),
    controlled: bool,
    away: bool,
    disconnected: bool,
    member: bool,
    countdown: u32,
}

impl Turn {
    fn current(state: &UpgradeGameState, base: &CommonGameState) -> Option<Self> {
        if base.stop_requested || base.paused {
            return None;
        }
        let position = match state.phase {
            UpgradePhase::Bury if state.current_position == state.dealer_position => {
                state.dealer_position
            }
            UpgradePhase::Play => state.current_position,
            _ => return None,
        };
        Some(Self {
            phase: state.phase,
            round_index: state.round_index,
            plays: state.play_history.len(),
            trump: state.rules.trump_suit,
            position,
            session: base.players.get(&position)?.0,
            control_revision: base.automatic_control_token(position),
            controlled: base.is_ai_position(position) || base.is_ai_takeover_position(position),
            away: base.is_away(position),
            disconnected: base.is_disconnected(position),
            member: base.is_member_position(position),
            countdown: base.turn_countdown,
        })
    }

    pub(super) fn capture(state: &UpgradeStateHandle) -> Option<Self> {
        let state = state.lock().unwrap();
        let base = state.base.lock().unwrap();
        Self::current(&state, &base)
    }

    pub(super) fn matches(self, state: &UpgradeStateHandle) -> bool {
        let guard = state.lock().unwrap();
        let base = guard.base.lock().unwrap();
        Self::current(&guard, &base) == Some(self)
    }

    pub(super) fn calculate(self, mut state: UpgradeGameState) -> Option<Action> {
        let intelligent = self.controlled || self.member;
        match self.phase {
            UpgradePhase::Bury if intelligent => {
                state.plan_timeout_bury().ok().flatten().map(Action::Bury)
            }
            UpgradePhase::Bury => state
                .choose_fallback_bury()
                .map(|cards| Action::Bury(BuryPlan { trump: None, cards })),
            UpgradePhase::Play if intelligent => {
                state.choose_timeout_play(self.position).map(Action::Play)
            }
            UpgradePhase::Play => state.choose_fallback_play(self.position).map(Action::Play),
            _ => None,
        }
    }
}

pub(super) fn prepare(
    state: &UpgradeStateHandle,
    play_time: u32,
    away_time: u32,
) -> Option<(Turn, UpgradeGameState)> {
    let state = state.lock().unwrap();
    let mut base = state.base.lock().unwrap();
    let turn = Turn::current(&state, &base)?;
    if !turn.controlled && turn.countdown > 0 {
        // 中途断线的座位使用较短的倒计时。
        let remaining = if turn.phase == UpgradePhase::Bury {
            turn.countdown
        } else {
            let limit = if turn.away || turn.disconnected {
                away_time
            } else {
                play_time
            };
            turn.countdown.min(limit.max(1))
        };
        base.turn_countdown = remaining - 1;
        return None;
    }
    drop(base);
    Some((turn, state.snapshot_for_automatic_action()))
}

pub(super) fn apply(
    room_key: &str,
    state: &UpgradeStateHandle,
    room: &RoomService,
    play_time: u32,
    turn: Turn,
    action: Option<Action>,
) -> Dispatch {
    let mut dispatch = Dispatch::default();
    let position = turn.position;
    let away = {
        let state = state.lock().unwrap();
        let mut base = state.base.lock().unwrap();
        if Turn::current(&state, &base) != Some(turn) {
            return dispatch;
        }
        if turn.controlled {
            None
        } else {
            let away_changed = base.mark_away(position);
            let takeover_changed = turn.member && base.mark_ai_takeover_position(position);
            (away_changed || takeover_changed).then(|| WsPositionEvent {
                position: position as i32,
                is_ai_takeover: base.is_ai_takeover_position(position),
            })
        }
    };
    if let Some(event) = away {
        room.broadcast(room_key, WsCode::AWAY as i32, event, &mut dispatch);
    }
    if turn.phase == UpgradePhase::Bury {
        let plan = match action {
            Some(Action::Bury(plan)) => Some(plan),
            _ => None,
        };
        commit_bury(room_key, state, room, play_time, plan, &mut dispatch);
    } else {
        let cards = match action {
            Some(Action::Play(cards)) => Some(cards),
            _ => None,
        };
        commit_play(room_key, state, room, play_time, cards, &mut dispatch);
    }
    dispatch
}

fn commit_bury(
    room_key: &str,
    state: &UpgradeStateHandle,
    room: &RoomService,
    play_time: u32,
    plan: Option<BuryPlan>,
    dispatch: &mut Dispatch,
) {
    let (position, name, bottom_card_count, hand, snapshot) = {
        let mut state = state.lock().unwrap();
        if state.apply_timeout_bury(plan) != Ok(true) {
            return;
        }
        state.set_turn_countdown(play_time);
        let position = state.dealer_position;
        (
            position,
            state.player_name(position),
            state.rules.bottom_card_count,
            state.private_hand(position),
            state.snapshot(),
        )
    };
    room.broadcast(
        room_key,
        UpgradeWsCode::BOTTOM_BURIED as i32,
        WsUpgradeBottomBuriedEvent {
            position: position as i32,
            name,
            bottom_card_count: bottom_card_count as i32,
        },
        dispatch,
    );
    send_private(
        room,
        room_key,
        position,
        UpgradeWsCode::HAND_UPDATED as i32,
        WsUpgradeHandEvent {
            position: position as i32,
            cards: hand,
            round_index: None,
        },
        dispatch,
    );
    room.broadcast(room_key, WsCode::TABLE_SNAPSHOT as i32, snapshot, dispatch);
}

fn commit_play(
    room_key: &str,
    state: &UpgradeStateHandle,
    room: &RoomService,
    play_time: u32,
    cards: Option<Vec<i32>>,
    dispatch: &mut Dispatch,
) {
    let mut state = state.lock().unwrap();
    let position = state.current_position;
    let resolution = cards
        .and_then(|cards| state.play_cards(position, cards).ok())
        .or_else(|| {
            let fallback = state.choose_fallback_play(position)?;
            state.play_cards(position, fallback).ok()
        });
    let result = resolution.map(|resolution| {
        if !resolution.finished {
            state.set_turn_countdown(play_time);
        }
        (
            WsUpgradePlayEvent {
                position: position as i32,
                name: state.player_name(position),
                cards: resolution.played_cards,
                trick_index: state.trick_index,
                next_position: state.current_position as i32,
                remaining_hand_count: state.private_hand(position).len() as i32,
                failed_throw: resolution.failed_throw,
            },
            state.snapshot(),
            resolution.finished.then(|| state.settlement_event()),
        )
    });
    drop(state);
    if let Some((played, snapshot, settlement)) = result {
        room.broadcast(room_key, WsCode::PLAY as i32, played, dispatch);
        room.broadcast(room_key, WsCode::TABLE_SNAPSHOT as i32, snapshot, dispatch);
        if let Some(settlement) = settlement {
            room.broadcast(room_key, WsCode::GAME_OVER as i32, settlement, dispatch);
        }
    }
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
