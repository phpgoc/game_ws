//! 在锁内取牌面快照，策略在锁外计算，裁判在锁内提交。
use std::sync::{Mutex as StateMutex, OnceLock};

use tokio::sync::Semaphore;
use ws_common::{AutomaticCalculation, CommonGameState, SessionId, calculate_automatic_action};

use super::*;
use crate::ai::{AutomaticDecision, AutomaticJob, apply_turn, prepare_automatic_job};
use crate::game::{
    can_claim_hu_with_configs, can_self_draw_hu_with_configs, claim_window_matches_source,
    perform_self_draw_hu,
};

#[derive(PartialEq, Eq)]
struct Seat {
    position: usize,
    session: SessionId,
    control_revision: (u64, u64),
    bot: bool,
}

#[derive(PartialEq, Eq)]
enum Input {
    Turn(Seat),
    Claims {
        seats: Vec<Seat>,
        responses: HashMap<usize, ClaimResponse>,
    },
}

impl Input {
    fn current(state: &ShenyangMahjongLoopState) -> Option<Self> {
        let common = state.base.lock().unwrap();
        let seat = |position| {
            let bot = common.is_ai_position(position);
            if !bot && !common.is_ai_takeover_position(position) {
                return None;
            }
            Some(Seat {
                position,
                session: common.players.get(&position)?.0,
                control_revision: common.automatic_control_token(position),
                bot,
            })
        };
        if let Some(window) = &state.claim_window {
            let seats = window
                .eligible_positions
                .iter()
                .copied()
                .filter(|p| !window.responses.contains_key(p))
                .filter_map(seat)
                .collect::<Vec<_>>();
            (!seats.is_empty()).then(|| Self::Claims {
                seats,
                responses: window.responses.clone(),
            })
        } else {
            seat(state.current_position).map(Self::Turn)
        }
    }
}

pub(super) struct Pending {
    window: LoopWindow,
    input: Input,
    job: AutomaticJob,
}

impl Pending {
    pub(super) fn new(
        state: &ShenyangMahjongLoopState,
        configs: &HashMap<String, i32>,
    ) -> Option<Self> {
        let input = Input::current(state)?;
        let positions = match &input {
            Input::Turn(seat) => vec![seat.position],
            Input::Claims { seats, .. } => seats.iter().map(|seat| seat.position).collect(),
        };
        Some(Self {
            window: LoopWindow::current(state),
            input,
            job: prepare_automatic_job(state, configs, &positions)?,
        })
    }
}

pub(super) struct Live<'a> {
    pub(super) room_service: &'a Mutex<RoomService>,
    pub(super) room_key: &'a str,
    pub(super) state: &'a Arc<StateMutex<ShenyangMahjongLoopState>>,
    pub(super) common: &'a Arc<StateMutex<CommonGameState>>,
    pub(super) loops: &'a LoopStateRegistry,
    pub(super) configs: &'a HashMap<String, i32>,
    pub(super) senders: &'a SessionSenders,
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

impl Live<'_> {
    fn matches(window: &LoopWindow, input: &Input, state: &ShenyangMahjongLoopState) -> bool {
        !should_stop(state)
            && window.matches(state)
            && Input::current(state).as_ref() == Some(input)
    }

    fn is_live(&self, room: &RoomService) -> bool {
        room_uses_common_state(room, self.room_key, self.common)
            && loop_is_registered(self.loops, self.room_key, self.state)
    }

    pub(super) async fn finish(
        &self,
        pending: Pending,
        slots: Arc<Semaphore>,
        decide: impl FnOnce(AutomaticJob) -> Option<AutomaticDecision> + Send + 'static,
    ) {
        let Pending { window, input, job } = pending;
        let is_current = || async {
            let room = self.room_service.lock().await;
            self.is_live(&room) && Self::matches(&window, &input, &self.state.lock().unwrap())
        };
        let AutomaticCalculation::Current(choice) =
            calculate_automatic_action(slots, is_current, move || decide(job)).await
        else {
            return;
        };
        let room = self.room_service.lock().await;
        if !self.is_live(&room) {
            return;
        }
        let mut dispatch = ws_common::Dispatch::default();
        {
            let mut state = self.state.lock().unwrap();
            if !Self::matches(&window, &input, &state) {
                return;
            }
            match input {
                Input::Turn(seat) => {
                    let applied = match choice {
                        Some(AutomaticDecision::Turn(choice)) => apply_turn(
                            &room,
                            self.room_key,
                            &mut state,
                            self.configs,
                            &mut dispatch,
                            choice,
                        ),
                        _ => false,
                    };
                    if !applied
                        && can_self_draw_hu_with_configs(&state, seat.position, self.configs)
                    {
                        perform_self_draw_hu(
                            &room,
                            self.room_key,
                            &mut state,
                            self.configs,
                            &mut dispatch,
                            seat.position,
                        );
                    } else if !applied {
                        let tile = auto_discard_tile(&state, seat.position);
                        perform_auto_discard_or_settle(
                            &room,
                            self.room_key,
                            &mut state,
                            self.configs,
                            &mut dispatch,
                            seat.position,
                            tile,
                        );
                    }
                }
                Input::Claims { seats, .. } => {
                    let mut choices = match choice {
                        Some(AutomaticDecision::Claims(choices)) => choices.into_iter().collect(),
                        _ => HashMap::new(),
                    };
                    let window = state.claim_window.as_ref().expect("validated claim window");
                    let tile = window.tile;
                    let matches_source = claim_window_matches_source(&state, window);
                    for seat in seats {
                        let p = seat.position;
                        let response = choices.remove(&p).unwrap_or_else(|| {
                            if matches_source
                                && can_claim_hu_with_configs(&state, p, tile, self.configs)
                            {
                                if state.is_ting(p) {
                                    ClaimResponse::Hu
                                } else {
                                    ClaimResponse::AiPass
                                }
                            } else {
                                ClaimResponse::Pass
                            }
                        });
                        if let Some(window) = &mut state.claim_window {
                            window.responses.entry(p).or_insert(response);
                        }
                    }
                    finish_claims(
                        &room,
                        self.room_key,
                        &mut state,
                        self.configs,
                        &mut dispatch,
                    );
                }
            }
        }
        if !dispatch.messages.is_empty() {
            deliver(dispatch, self.senders).await;
        }
    }
}

#[cfg(test)]
mod tests;
