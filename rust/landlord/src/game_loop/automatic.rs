//! 自动接管与动作各自完成状态变更和消息入队，策略计算位于两段提交之外。

use super::ai_decision::PreparedAiAction;
use super::*;

type State = Arc<std::sync::Mutex<LandlordLoopState>>;
type Common = Arc<std::sync::Mutex<ws_common::CommonGameState>>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct WaitingTurn {
    pub(super) phase: LandlordPhase,
    pub(super) position: usize,
    round: i32,
    calls: usize,
    plays: usize,
    control_revision: (u64, u64),
    countdown: u32,
}

impl WaitingTurn {
    #[cfg(test)]
    pub(super) fn capture(state: &State) -> Self {
        Self::current(&state.lock().unwrap())
    }

    pub(super) fn current(state: &LandlordLoopState) -> Self {
        let base = state.base.lock().unwrap();
        Self {
            phase: state.phase,
            position: state.current_position,
            round: state.settlement_round,
            calls: state.call_history.len(),
            plays: state.play_history.len(),
            control_revision: base.automatic_control_token(state.current_position),
            countdown: base.turn_countdown,
        }
    }

    fn matches(self, state: &LandlordLoopState) -> bool {
        // 阶段与座位相同也可能已换手；暂停往返不能借用旧等待扣秒或接管。
        Self::current(state) == self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Stop,
    Retry,
    Continue,
}

pub(super) struct Context<'a> {
    key: &'a str,
    state: &'a State,
    service: &'a Arc<Mutex<RoomService>>,
    senders: &'a SessionSenders,
    common: &'a Common,
}

impl<'a> Context<'a> {
    pub(super) fn new(
        key: &'a str,
        state: &'a State,
        service: &'a Arc<Mutex<RoomService>>,
        senders: &'a SessionSenders,
        common: &'a Common,
    ) -> Self {
        Self {
            key,
            state,
            service,
            senders,
            common,
        }
    }

    fn check(state: &LandlordLoopState, turn: WaitingTurn) -> Step {
        if state.stop_requested() || state.players_snapshot().len() != 3 {
            Step::Stop
        } else if state.is_paused() || !turn.matches(state) {
            Step::Retry
        } else {
            Step::Continue
        }
    }

    pub(super) async fn prepare(&self, turn: &mut WaitingTurn) -> Step {
        let room = self.service.lock().await;
        if !room_matches_common(&room, self.key, self.common) {
            return Step::Stop;
        }
        let should_promote = {
            let state = self.state.lock().unwrap();
            let status = Self::check(&state, *turn);
            if status != Step::Continue {
                return status;
            }
            !state.action_received()
                && !state.is_ai_controlled_position(turn.position)
                && state.turn_countdown() == 0
        };
        // 查询会员标记会经过真实游戏包装器重新锁牌局，因此不能持有 state guard。
        if should_promote && room.room_position_has_active_membership(self.key, turn.position) {
            let event = {
                let state = self.state.lock().unwrap();
                let status = Self::check(&state, *turn);
                if status != Step::Continue {
                    return status;
                }
                if state.action_received()
                    || state.is_ai_controlled_position(turn.position)
                    || state.turn_countdown() != 0
                {
                    None
                } else {
                    let mut base = state.base.lock().unwrap();
                    let away_changed = base.mark_away(turn.position);
                    let takeover_changed = base.mark_ai_takeover_position(turn.position);
                    let event = (away_changed || takeover_changed).then(|| WsPositionEvent {
                        position: turn.position as i32,
                        is_ai_takeover: base.is_ai_takeover_position(turn.position),
                    });
                    drop(base);
                    // 只接纳本次服务锁内合法超时接管造成的版本变化。BACK 等
                    // 外部控制变化不能借这个刷新使旧等待重新生效。
                    *turn = WaitingTurn::current(&state);
                    event
                }
            };
            if let Some(event) = event {
                let dispatch = dispatch_all(
                    self.key,
                    WsCode::AWAY as i32,
                    serde_json::to_value(event).unwrap_or_default(),
                    &room,
                );
                send_dispatch(dispatch, self.senders).await;
            }
        }
        Step::Continue
    }

    pub(super) async fn commit(
        &self,
        turn: WaitingTurn,
        prepared: Option<PreparedAiAction>,
    ) -> Step {
        let room = self.service.lock().await;
        if !room_matches_common(&room, self.key, self.common) {
            return Step::Stop;
        }
        let member = room.room_position_has_active_membership(self.key, turn.position);
        let (away, event) = {
            let mut state = self.state.lock().unwrap();
            let status = Self::check(&state, turn);
            if status != Step::Continue {
                return status;
            }
            if state.action_received() {
                return Step::Continue;
            }
            if prepared
                .as_ref()
                .is_some_and(|plan| !plan.is_current(&state))
            {
                return Step::Retry;
            }
            if state.is_ai_controlled_position(turn.position) {
                let Some(prepared) = prepared else {
                    return Step::Retry;
                };
                if prepared.plan.bomb_signal {
                    activate_ai_bomb_signal(&mut state, turn.position);
                }
                let reason = if state.is_ai_takeover_position(turn.position)
                    && !state.is_ai_position(turn.position)
                    && !state.is_away(turn.position)
                {
                    AutoActionReason::MemberTimeout
                } else {
                    AutoActionReason::Ai
                };
                handle_automatic_action_with_plan(
                    &mut state,
                    reason,
                    prepared.plan.play,
                    prepared.bid,
                )
            } else if state.turn_countdown() > 0 {
                let next = state.turn_countdown() - 1;
                state.set_turn_countdown(next);
                return Step::Retry;
            } else if member {
                // 会员标记可能在 prepare 后变化；回到接管提交，不按普通超时消费。
                return Step::Retry;
            } else {
                handle_automatic_action(&mut state, AutoActionReason::Timeout)
            }
        };
        let mut dispatch = Vec::new();
        if let Some(position) = away {
            dispatch.extend(dispatch_all(
                self.key,
                WsCode::AWAY as i32,
                serde_json::to_value(WsPositionEvent {
                    position: position as i32,
                    is_ai_takeover: room.room_position_is_ai_takeover(self.key, position),
                })
                .unwrap_or_default(),
                &room,
            ));
        }
        if let Some(event) = event {
            let (code, data) = match event {
                AutoBroadcastEvent::Call(payload) => {
                    (WsCode::CALL_LANDLORD, serde_json::to_value(payload))
                }
                AutoBroadcastEvent::Play(payload) => (WsCode::PLAY, serde_json::to_value(payload)),
            };
            dispatch.extend(dispatch_all(
                self.key,
                code as i32,
                data.unwrap_or_default(),
                &room,
            ));
        }
        send_dispatch(dispatch, self.senders).await;
        Step::Continue
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod countdown_tests;
