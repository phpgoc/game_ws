use std::sync::{Arc, Mutex};
use std::time::Duration;

use share_type_public::{DominoesActionSource, DominoesPhase, WsDominoesLegalPlay};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use ws_common::{CommonGameState, Dispatch, RoomService, SessionSenders};

use crate::action;
use crate::core::{DISCONNECTED_TURN_SECONDS, DominoesRoundState};
use crate::game::{
    StateHandle, StateRegistry, append_action_outcome, append_round_start_bundle,
    append_snapshot_and_turn, append_starter_selected, round_start_bundle,
};

const LOOP_POLL: Duration = Duration::from_millis(100);
const COUNTDOWN_TICK: Duration = Duration::from_secs(1);
const AI_TURN_SECONDS: u32 = 1;

mod automatic;

fn room_matches_common(
    room_service: &RoomService,
    room_key: &str,
    expected_common: &Arc<Mutex<CommonGameState>>,
) -> bool {
    room_service
        .room_common_state(room_key)
        .is_some_and(|current| Arc::ptr_eq(&current, expected_common))
}

fn state_should_stop(state: &DominoesRoundState) -> bool {
    if state.phase == DominoesPhase::GameOver {
        return true;
    }
    let common = state.base.lock().expect("dominoes common state lock");
    common.stop_requested || common.players.len() != state.positions.len()
}

fn automatic_source_and_cap(state: &DominoesRoundState) -> (Option<DominoesActionSource>, u32) {
    let common = state.base.lock().expect("dominoes common state lock");
    let position = state.current_position;
    let source = automatic_source(&common, position);
    if source.is_some() {
        return (source, AI_TURN_SECONDS);
    }
    if common.is_away(position) || common.is_disconnected(position) {
        return (None, DISCONNECTED_TURN_SECONDS);
    }
    (None, state.remaining_seconds)
}

fn automatic_source(common: &CommonGameState, position: usize) -> Option<DominoesActionSource> {
    if common.is_ai_position(position) {
        Some(DominoesActionSource::NativeAi)
    } else if common.is_ai_takeover_position(position) {
        Some(DominoesActionSource::AiTakeover)
    } else {
        None
    }
}

fn is_paused(state: &DominoesRoundState) -> bool {
    state
        .base
        .lock()
        .expect("dominoes common state lock")
        .paused
}

async fn send_dispatch(dispatch: Dispatch, senders: &SessionSenders) {
    if let Err(error) = ws_common::deliver_dispatch(dispatch, senders).await {
        ws_common::tracing::warn!(?error, "game event delivery failed");
    }
}

fn remove_registry_state(room_key: &str, state: &StateHandle, states: &StateRegistry) {
    // GameOver 仍允许玩家重连查看最终结算；下一次 START 会主动清理这份终局状态。
    if state.lock().expect("dominoes state lock").phase == DominoesPhase::GameOver {
        return;
    }
    remove_registered_state_if_same(room_key, state, states);
}

fn remove_registered_state_if_same(room_key: &str, state: &StateHandle, states: &StateRegistry) {
    let mut states = states.lock().expect("dominoes registry lock");
    if states
        .get(room_key)
        .is_some_and(|current| Arc::ptr_eq(current, state))
    {
        states.remove(room_key);
    }
}

#[derive(Debug)]
enum LoopStep {
    Stop,
    Again,
    Poll,
    Countdown(Countdown),
    Decide(automatic::Decision),
}

#[derive(Debug, Clone, Copy)]
struct Countdown {
    revision: i32,
    pause_revision: u64,
}

impl Countdown {
    fn current(state: &DominoesRoundState) -> Self {
        Self {
            revision: state.turn_revision,
            pause_revision: state
                .base
                .lock()
                .expect("dominoes common state lock")
                .automatic_control_token(state.current_position)
                .0,
        }
    }

    fn matches(self, state: &DominoesRoundState) -> bool {
        let current = Self::current(state);
        self.revision == current.revision && self.pause_revision == current.pause_revision
    }
}

/// 调用方持有房间锁和牌局锁；状态变更、快照及私牌属于同一次提交。
/// 等待倒计时在锁外进行，唤醒后只扣减仍属于同一决策窗口的时间。
fn advance_loop(
    state: &mut DominoesRoundState,
    room_service: &RoomService,
    room_key: &str,
    tick_revision: Option<Countdown>,
    dispatch: &mut Dispatch,
) -> LoopStep {
    if state_should_stop(state) {
        return LoopStep::Stop;
    }
    if is_paused(state) {
        return LoopStep::Poll;
    }
    // 暂停和恢复可能全部发生在这一次睡眠中；仅检查当前 paused 或公开
    // turn_revision 无法识别旧计时。控制代次只在服务端校验，不续满操作时间。
    let mut changed = if let Some(tick) = tick_revision.filter(|tick| tick.matches(state)) {
        match state.phase {
            DominoesPhase::StarterSelection => state.tick_starter_selection(tick.revision),
            DominoesPhase::Play => state.tick_remaining_seconds(tick.revision),
            DominoesPhase::RoundOver => state.tick_round_transition(tick.revision),
            DominoesPhase::GameOver => false,
        }
    } else {
        false
    };

    if let Ok(Some(outcome)) = action::forced_no_playable_turn(state) {
        append_action_outcome(room_service, room_key, outcome, dispatch);
        return LoopStep::Again;
    }
    let (mut source, cap) = automatic_source_and_cap(state);
    if matches!(
        state.phase,
        DominoesPhase::Play | DominoesPhase::StarterSelection
    ) {
        changed |= state.cap_remaining_seconds(cap);
        if state.remaining_seconds == 0 && source.is_none() {
            let mut common = state.base.lock().expect("dominoes common state lock");
            if let Some(event) = common.take_over_timed_out_seat(state.current_position) {
                source = automatic_source(&common, state.current_position);
                drop(common);
                room_service.broadcast_connected(
                    room_key,
                    share_type_public::WsCode::AWAY as i32,
                    event,
                    dispatch,
                );
            }
        }
    }
    if state.remaining_seconds == 0 {
        match state.phase {
            DominoesPhase::StarterSelection => {
                if let Some(slot) = state.automatic_starter_slot()
                    && let Ok(result) = state.select_starter_slot(state.current_position, slot)
                {
                    append_starter_selected(
                        room_service,
                        room_key,
                        result,
                        source.unwrap_or(DominoesActionSource::Timeout),
                        dispatch,
                    );
                    if result.starter_position.is_some() {
                        append_round_start_bundle(
                            room_service,
                            room_key,
                            round_start_bundle(state),
                            dispatch,
                        );
                    } else {
                        append_snapshot_and_turn(
                            room_service,
                            room_key,
                            &state.table_snapshot(),
                            dispatch,
                        );
                    }
                    return LoopStep::Again;
                }
            }
            DominoesPhase::Play => {
                if source.is_some()
                    && let Some(decision) = automatic::Decision::new(state)
                {
                    return LoopStep::Decide(decision);
                }
                return commit_automatic_play(
                    state,
                    room_service,
                    room_key,
                    source.unwrap_or(DominoesActionSource::Timeout),
                    None,
                    dispatch,
                );
            }
            DominoesPhase::RoundOver => {
                if state.start_next_round().is_ok() {
                    append_round_start_bundle(
                        room_service,
                        room_key,
                        round_start_bundle(state),
                        dispatch,
                    );
                    return LoopStep::Again;
                }
            }
            DominoesPhase::GameOver => return LoopStep::Stop,
        }
        // 错误状态不能形成占满执行器的零等待循环。
        state.remaining_seconds = 1;
        changed = true;
    }
    if changed {
        append_snapshot_and_turn(room_service, room_key, &state.table_snapshot(), dispatch);
    }
    LoopStep::Countdown(Countdown::current(state))
}

fn commit_automatic_play(
    state: &mut DominoesRoundState,
    room: &RoomService,
    room_key: &str,
    source: DominoesActionSource,
    selected: Option<WsDominoesLegalPlay>,
    dispatch: &mut Dispatch,
) -> LoopStep {
    match action::automatic_turn(state, source, |_, _, legal| selected.unwrap_or(legal[0])) {
        Ok(outcome) => {
            append_action_outcome(room, room_key, outcome, dispatch);
            LoopStep::Again
        }
        Err(error) => {
            ws_common::dlog!(
                ws_common::tracing::Level::WARN,
                "[dominoes] automatic turn failed: {}",
                error.message()
            );
            state.remaining_seconds = 1;
            append_snapshot_and_turn(room, room_key, &state.table_snapshot(), dispatch);
            LoopStep::Countdown(Countdown::current(state))
        }
    }
}

struct GameLoop {
    key: String,
    state: StateHandle,
    states: StateRegistry,
    service: Arc<AsyncMutex<RoomService>>,
    senders: SessionSenders,
    common: Arc<Mutex<CommonGameState>>,
}

impl GameLoop {
    fn is_current(&self, room: &RoomService) -> bool {
        if !room_matches_common(room, &self.key, &self.common) {
            return false;
        }
        // 当前实例先检查两把锁，再查索引；提前移除损坏索引不能绕过监督。
        {
            let state = self.state.lock().expect("dominoes state lock");
            drop(state.base.lock().expect("dominoes common state lock"));
        }
        self.states
            .lock()
            .expect("dominoes registry lock")
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.state))
    }

    async fn cleanup(&self) {
        let room = self.service.lock().await;
        if !room_matches_common(&room, &self.key, &self.common) {
            // 已换局时不再读取旧锁，即使旧局已中毒或是终局，也只移除自己的索引。
            remove_registered_state_if_same(&self.key, &self.state, &self.states);
        } else if self.is_current(&room) {
            remove_registry_state(&self.key, &self.state, &self.states);
        }
    }

    async fn advance(
        &self,
        tick_revision: Option<Countdown>,
        slots: Arc<Semaphore>,
        choose: impl FnOnce(&DominoesRoundState, usize, &[WsDominoesLegalPlay]) -> WsDominoesLegalPlay
        + Send
        + 'static,
    ) -> LoopStep {
        let room = self.service.lock().await;
        if !self.is_current(&room) {
            return LoopStep::Stop;
        }
        let mut dispatch = Dispatch::default();
        let step = {
            let mut state = self.state.lock().expect("dominoes state lock");
            advance_loop(&mut state, &room, &self.key, tick_revision, &mut dispatch)
        };
        // 先让已提交的事件入队，再允许前台请求或下一次托管提交。
        if !dispatch.messages.is_empty() {
            send_dispatch(dispatch, &self.senders).await;
        }
        drop(room);
        match step {
            LoopStep::Decide(decision) => self.finish_decision(decision, slots, choose).await,
            step => step,
        }
    }
}

pub(crate) fn start_game_loop(
    room_key: String,
    state: StateHandle,
    room_service: Arc<AsyncMutex<RoomService>>,
    senders: SessionSenders,
    states: StateRegistry,
    guard: ws_common::GameLoopGuard,
) {
    let supervisor_service = Arc::clone(&room_service);
    let supervisor_senders = Arc::clone(&senders);
    let pending = ws_common::GameLoopRegistration::new(room_key.clone(), &state, &states);
    let game_loop = async move {
        let common = Arc::clone(&state.lock().expect("dominoes state lock").base);
        let game = GameLoop {
            key: room_key,
            state,
            states: Arc::clone(&states),
            service: room_service,
            senders,
            common,
        };
        let slots = automatic::calculation_slots();
        let mut tick_revision = None;
        loop {
            match game
                .advance(
                    tick_revision.take(),
                    Arc::clone(&slots),
                    crate::ai::choose_play,
                )
                .await
            {
                LoopStep::Stop => break,
                LoopStep::Again => {}
                LoopStep::Poll => tokio::time::sleep(LOOP_POLL).await,
                LoopStep::Countdown(revision) => {
                    tokio::time::sleep(COUNTDOWN_TICK).await;
                    tick_revision = Some(revision);
                }
                LoopStep::Decide(_) => unreachable!("advance resolves AI decisions"),
            }
        }
        game.cleanup().await;
    };
    guard.spawn(
        supervisor_service,
        supervisor_senders,
        pending.run(game_loop),
    );
}

#[cfg(test)]
#[path = "game_loop/tests.rs"]
mod tests;
