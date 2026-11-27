use super::*;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use ws_common::CommonGameState;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Turn {
    round_index: i32,
    plays: usize,
    position: usize,
    session: SessionId,
    controlled: bool,
    away: bool,
    disconnected: bool,
    member: bool,
    countdown: u32,
}

impl Turn {
    fn current(state: &UpgradeGameState, base: &CommonGameState) -> Option<Self> {
        if state.phase != UpgradePhase::Play || base.stop_requested || base.paused {
            return None;
        }
        let position = state.current_position;
        Some(Self {
            round_index: state.round_index,
            plays: state.play_history.len(),
            position,
            session: base.players.get(&position)?.0,
            controlled: base.is_ai_position(position) || base.is_ai_takeover_position(position),
            away: base.is_away(position),
            disconnected: base.is_disconnected(position),
            member: base.is_member_position(position),
            countdown: base.turn_countdown,
        })
    }

    pub(super) fn matches(self, state: &UpgradeStateHandle) -> bool {
        let guard = state.lock().unwrap();
        let base = guard.base.lock().unwrap();
        Self::current(&guard, &base) == Some(self)
    }

    pub(super) fn position(self) -> usize {
        self.position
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
        let limit = if turn.away || turn.disconnected {
            away_time
        } else {
            play_time
        };
        base.turn_countdown = turn.countdown.min(limit.max(1)) - 1;
        return None;
    }
    drop(base);
    Some((turn, state.snapshot_for_automatic_play()))
}

pub(super) fn apply(
    room_key: &str,
    state: &UpgradeStateHandle,
    room: &RoomService,
    play_time: u32,
    turn: Turn,
    cards: Option<Vec<i32>>,
) -> Dispatch {
    let mut dispatch = Dispatch::default();
    let mut state = state.lock().unwrap();
    let current = Turn::current(&state, &state.base.lock().unwrap());
    if current != Some(turn) {
        return dispatch;
    }
    let position = turn.position;
    let away = (!turn.controlled)
        .then(|| mark_timed_out_human(&state, position, turn.member.then_some(position)))
        .flatten();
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
    if let Some(event) = away {
        room.broadcast(room_key, WsCode::AWAY as i32, event, &mut dispatch);
    }
    if let Some((played, snapshot, settlement)) = result {
        room.broadcast(room_key, WsCode::PLAY as i32, played, &mut dispatch);
        room.broadcast(
            room_key,
            WsCode::TABLE_SNAPSHOT as i32,
            snapshot,
            &mut dispatch,
        );
        if let Some(settlement) = settlement {
            room.broadcast(
                room_key,
                WsCode::GAME_OVER as i32,
                settlement,
                &mut dispatch,
            );
        }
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
