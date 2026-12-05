//! 计算线程仅持有公开观察，禁止在持有牌局锁时等待 AI 推理。

use super::*;

#[cfg(feature = "official")]
use crate::ai::{AiObservation, choose_bid_from_observation, choose_play_from_observation};

pub(super) struct PreparedAiAction {
    phase: LandlordPhase,
    position: usize,
    control_revision: (u64, u64),
    #[cfg(feature = "official")]
    observation: AiObservation,
    pub(super) plan: PlannedAiAction,
    pub(super) bid: Option<u8>,
}

impl PreparedAiAction {
    pub(super) fn is_current(&self, state: &LandlordLoopState) -> bool {
        let same_turn = active_ai_turn(state)
            && state.phase == self.phase
            && state.current_position == self.position
            && state
                .base
                .lock()
                .unwrap()
                .automatic_control_token(self.position)
                == self.control_revision;
        #[cfg(feature = "official")]
        return same_turn
            && AiObservation::from_state(state, self.position).as_ref() == Some(&self.observation);
        #[cfg(not(feature = "official"))]
        same_turn
    }
}

fn active_ai_turn(state: &LandlordLoopState) -> bool {
    !state.stop_requested()
        && !state.is_paused()
        && !state.action_received()
        && state.players_snapshot().len() == 3
        && state.is_ai_controlled_position(state.current_position)
        && matches!(
            state.phase,
            LandlordPhase::CallLandlord | LandlordPhase::Play
        )
}

#[cfg(feature = "official")]
fn calculation_slots() -> Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| {
        // 先用有界 CPU 并行度，容量结论仍需真实房间压力评估。
        let count = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 8);
        Arc::new(tokio::sync::Semaphore::new(count))
    }))
}

#[cfg(feature = "official")]
pub(super) async fn prepare_ai_action_live<Check: std::future::Future<Output = bool> + Send>(
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
    is_live: impl Fn() -> Check + Sync,
) -> Option<PreparedAiAction> {
    prepare_with_live(
        state,
        calculation_slots(),
        |observation| {
            if observation.phase == LandlordPhase::CallLandlord {
                (Some(choose_bid_from_observation(&observation)), None)
            } else {
                (None, Some(choose_play_from_observation(&observation)))
            }
        },
        is_live,
    )
    .await
}

#[cfg(feature = "official")]
pub(super) async fn prepare_with_live<Check: std::future::Future<Output = bool> + Send>(
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
    slots: Arc<tokio::sync::Semaphore>,
    calculate: impl FnOnce(AiObservation) -> (Option<u8>, Option<Vec<i32>>) + Send + 'static,
    is_live: impl Fn() -> Check + Sync,
) -> Option<PreparedAiAction> {
    if !is_live().await {
        return None;
    }
    let (observation, control_revision) = {
        let state = state.lock().unwrap();
        if !active_ai_turn(&state) {
            return None;
        }
        let observation = AiObservation::from_state(&state, state.current_position)?;
        let revision = state
            .base
            .lock()
            .unwrap()
            .automatic_control_token(state.current_position);
        (observation, revision)
    };
    let mut prepared = PreparedAiAction {
        phase: observation.phase,
        position: observation.position,
        control_revision,
        observation: observation.clone(),
        plan: PlannedAiAction {
            delay: AI_ACTION_DELAY,
            bomb_signal: false,
            play: None,
        },
        bid: None,
    };
    let ws_common::AutomaticCalculation::Current(result) = ws_common::calculate_automatic_action(
        slots,
        || async { is_live().await && prepared.is_current(&state.lock().unwrap()) },
        move || Some(calculate(observation)),
    )
    .await
    else {
        return None;
    };
    if !is_live().await {
        return None;
    }
    let state = state.lock().unwrap();
    if !prepared.is_current(&state) {
        return None;
    }
    let strategy_returned = result.is_some();
    let strategy_action = result.filter(|(bid, play)| match prepared.phase {
        LandlordPhase::CallLandlord => {
            bid.is_some_and(|score| score <= 3 && (score == 0 || u32::from(score) > state.score))
                && play.is_none()
        }
        LandlordPhase::Play => {
            bid.is_none()
                && play.as_deref().is_some_and(|cards| {
                    crate::play_validator::validate_play_request(&state, prepared.position, cards)
                })
        }
        _ => false,
    });
    if strategy_returned && strategy_action.is_none() {
        ws_common::tracing::warn!("invalid landlord AI action; using fallback");
    }
    let use_strategy = strategy_action.is_some();
    let (bid, play) = strategy_action.unwrap_or_else(|| match prepared.phase {
        LandlordPhase::CallLandlord => (Some(0), None),
        _ => (None, Some(choose_timeout_play(&state, prepared.position))),
    });
    if play.as_deref().is_some_and(|cards| {
        !crate::play_validator::validate_play_request(&state, prepared.position, cards)
    }) {
        return None;
    }
    prepared.bid = bid;
    prepared.plan.bomb_signal = use_strategy
        && play
            .as_deref()
            .is_some_and(|cards| should_signal_ai_bomb(&state, prepared.position, cards));
    prepared.plan.delay = if prepared.plan.bomb_signal {
        AI_BOMB_SIGNAL_DELAY
    } else {
        AI_ACTION_DELAY
    };
    prepared.plan.play = play;
    Some(prepared)
}

#[cfg(not(feature = "official"))]
pub(super) async fn prepare_ai_action_live<Check: std::future::Future<Output = bool> + Send>(
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
    is_live: impl Fn() -> Check + Sync,
) -> Option<PreparedAiAction> {
    if !is_live().await {
        return None;
    }
    let state = state.lock().unwrap();
    if !active_ai_turn(&state) {
        return None;
    }
    let control_revision = state
        .base
        .lock()
        .unwrap()
        .automatic_control_token(state.current_position);
    Some(PreparedAiAction {
        phase: state.phase,
        position: state.current_position,
        control_revision,
        plan: plan_ai_action(&state, state.current_position),
        bid: (state.phase == LandlordPhase::CallLandlord)
            .then(|| choose_bid(&state, state.current_position)),
    })
}

#[cfg(test)]
pub(super) async fn prepare_ai_action(
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
) -> Option<PreparedAiAction> {
    prepare_ai_action_live(state, || async { true }).await
}

#[cfg(all(test, feature = "official"))]
async fn prepare_with(
    state: &Arc<std::sync::Mutex<LandlordLoopState>>,
    slots: Arc<tokio::sync::Semaphore>,
    calculate: impl FnOnce(AiObservation) -> (Option<u8>, Option<Vec<i32>>) + Send + 'static,
) -> Option<PreparedAiAction> {
    prepare_with_live(state, slots, calculate, || async { true }).await
}

#[cfg(all(test, feature = "official"))]
mod tests;
