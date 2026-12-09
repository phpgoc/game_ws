//! 牌局变更及其消息入队由同一段服务锁串行化。

use super::*;
use tokio::sync::Semaphore;

struct Loop {
    key: String,
    state: TractorStateHandle,
    service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    states: StateRegistry,
    common: Arc<std::sync::Mutex<ws_common::CommonGameState>>,
    configs: HashMap<String, i32>,
}

enum Step {
    Stop,
    Wait(Duration),
    Settle(Duration),
}

pub(super) fn start(
    key: String,
    state: TractorStateHandle,
    service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    states: StateRegistry,
    guard: ws_common::GameLoopGuard,
) {
    let pending = ws_common::GameLoopRegistration::new(key.clone(), &state, &states);
    let supervisor_service = Arc::clone(&service);
    let supervisor_senders = Arc::clone(&senders);
    let game_loop = async move {
        let common = state.lock().unwrap().base.clone();
        let configs = {
            let room = service.lock().await;
            if !room_uses_common_state(&room, &key, &common) {
                drop(room);
                remove_registered_state_if_same(&states, &key, &state);
                return;
            }
            room.room_configs(&key).unwrap_or_default()
        };
        Loop {
            key,
            state,
            service,
            senders,
            states,
            common,
            configs,
        }
        .run()
        .await;
    };
    guard.spawn(
        supervisor_service,
        supervisor_senders,
        pending.run(game_loop),
    );
}

impl Loop {
    fn status(&self) -> (bool, bool, TractorPhase) {
        let state = self.state.lock().unwrap();
        let base = state.base.lock().unwrap();
        (base.stop_requested(), base.paused, state.phase)
    }

    fn current_status(&self, room: &RoomService) -> Option<(bool, bool, TractorPhase)> {
        if !room_uses_common_state(room, &self.key, &self.common) {
            return None;
        }
        // 当前实例先检查锁中毒，再查索引；损坏索引提前清理不能绕过监督。
        let status = self.status();
        self.states
            .lock()
            .unwrap()
            .get(&self.key)
            .is_some_and(|state| Arc::ptr_eq(state, &self.state))
            .then_some(status)
    }

    async fn step(&self, scheduled: Option<automatic::Turn>) -> Step {
        self.step_with_automatic(
            scheduled,
            automatic::calculation_slots(),
            automatic::Turn::calculate,
        )
        .await
    }

    async fn step_with_automatic(
        &self,
        scheduled: Option<automatic::Turn>,
        slots: Arc<Semaphore>,
        calculate: impl FnOnce(automatic::Turn, TractorGameState) -> Option<automatic::Action>
        + Send
        + 'static,
    ) -> Step {
        let room = self.service.lock().await;
        let Some((stopped, paused, phase)) = self.current_status(&room) else {
            return Step::Stop;
        };
        if stopped {
            return Step::Stop;
        }
        if paused {
            return Step::Wait(Duration::from_secs(1));
        }
        // 睡眠只属于安排它的那一手。暂停往返、人工埋牌或出牌后，旧唤醒
        // 不能消耗新窗口，也不能沿用短 AI 间隔扣减新的人类操作时间。
        if matches!(phase, TractorPhase::Bury | TractorPhase::Play)
            && scheduled != automatic::Turn::capture(&self.state)
        {
            return Step::Wait(action_loop_delay(
                &self.configs,
                &self.state.lock().unwrap(),
            ));
        }
        match phase {
            TractorPhase::Deal => {
                let delay = deal_step_delay(&self.configs, &self.state.lock().unwrap());
                let dispatch = build_deal_dispatch(&self.key, &room, &self.state, &self.configs);
                deliver(dispatch, &self.senders).await;
                Step::Wait(delay)
            }
            TractorPhase::Bury | TractorPhase::Play => {
                let prepared = automatic::prepare(&self.state, &self.configs);
                drop(room);
                if let Some((turn, snapshot)) = prepared {
                    self.run_automatic(turn, snapshot, slots, calculate).await;
                }
                Step::Wait(action_loop_delay(
                    &self.configs,
                    &self.state.lock().unwrap(),
                ))
            }
            TractorPhase::Settlement => {
                Step::Settle(Duration::from_secs(settlement_time(&self.configs)))
            }
            _ => Step::Wait(Duration::from_secs(1)),
        }
    }

    async fn is_current(&self, turn: automatic::Turn) -> bool {
        let room = self.service.lock().await;
        self.current_status(&room).is_some() && turn.matches(&self.state)
    }

    async fn run_automatic(
        &self,
        turn: automatic::Turn,
        snapshot: TractorGameState,
        slots: Arc<Semaphore>,
        calculate: impl FnOnce(automatic::Turn, TractorGameState) -> Option<automatic::Action>
        + Send
        + 'static,
    ) {
        let ws_common::AutomaticCalculation::Current(action) =
            ws_common::calculate_automatic_action(
                slots,
                || self.is_current(turn),
                move || calculate(turn, snapshot),
            )
            .await
        else {
            return;
        };
        let room = self.service.lock().await;
        if self.current_status(&room).is_some() {
            let dispatch =
                automatic::apply(&self.key, &self.state, &room, &self.configs, turn, action);
            deliver(dispatch, &self.senders).await;
        }
    }

    async fn finish_settlement(&self) -> Option<Duration> {
        let mut room = self.service.lock().await;
        let Some((stopped, paused, phase)) = self.current_status(&room) else {
            return None;
        };
        if stopped {
            return None;
        }
        if paused {
            return Some(Duration::from_secs(1));
        }
        if phase != TractorPhase::Settlement {
            return Some(Duration::ZERO);
        }
        let (advanced, lobby, snapshot) = {
            let mut state = self.state.lock().unwrap();
            if state.match_finished() {
                state.reset_to_lobby();
                (false, true, state.snapshot())
            } else {
                let advanced = matches!(state.advance_after_settlement(), Ok(true));
                if advanced {
                    state.set_turn_countdown(0);
                }
                (advanced, false, state.snapshot())
            }
        };
        let mut dispatch = Dispatch::default();
        if lobby {
            for (session, _, position, _) in room.room_members(&self.key) {
                push_direct_event(
                    &mut dispatch,
                    session,
                    TractorWsCode::HAND_UPDATED as i32,
                    WsTractorHandEvent {
                        position: position as i32,
                        cards: Vec::new(),
                        round_index: None,
                    },
                );
            }
            push_table_snapshot(&self.key, &room, snapshot, &mut dispatch);
            room.clear_room_game_state_if_same(&self.key, &self.common);
            remove_registered_state_if_same(&self.states, &self.key, &self.state);
        } else if advanced {
            room.broadcast(
                &self.key,
                WsCode::START as i32,
                serde_json::json!({}),
                &mut dispatch,
            );
            push_table_snapshot(&self.key, &room, snapshot, &mut dispatch);
        }
        deliver(dispatch, &self.senders).await;
        (!lobby).then_some(Duration::ZERO)
    }

    async fn next_wait(&self, delay: Duration) -> Option<(Duration, Option<automatic::Turn>)> {
        let room = self.service.lock().await;
        let (stopped, _, _) = self.current_status(&room)?;
        if stopped {
            return None;
        }
        let turn = automatic::Turn::capture(&self.state);
        // 最后一张发完牌时，下一次等待应是完整的埋牌间隔，而非逐张发牌间隔。
        let delay = if turn.is_some() {
            action_loop_delay(&self.configs, &self.state.lock().unwrap())
        } else {
            delay
        };
        Some((delay, turn))
    }

    async fn sleep_or_stop(&self, duration: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            {
                let room = self.service.lock().await;
                if self
                    .current_status(&room)
                    .is_none_or(|(stopped, _, _)| stopped)
                {
                    return true;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            // 逐段检查身份；服务锁竞争耗时计入原等待，不能重新借给旧窗口。
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
            )
            .await;
        }
    }

    async fn run(self) {
        // 从已存在的人工操作窗口启动时，也先等完整间隔再扣第一秒。
        let mut scheduled = None;
        loop {
            let delay = match self.step(scheduled.take()).await {
                Step::Stop => break,
                Step::Wait(delay) => delay,
                Step::Settle(delay) => {
                    if self.sleep_or_stop(delay).await {
                        break;
                    }
                    let Some(delay) = self.finish_settlement().await else {
                        break;
                    };
                    delay
                }
            };
            let Some((delay, turn)) = self.next_wait(delay).await else {
                break;
            };
            if self.sleep_or_stop(delay).await {
                break;
            }
            scheduled = turn;
        }
        let mut room = self.service.lock().await;
        if self.current_status(&room).is_some() {
            room.clear_room_game_state_if_same(&self.key, &self.common);
        }
        remove_registered_state_if_same(&self.states, &self.key, &self.state);
    }
}

#[cfg(test)]
#[path = "settlement_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "automatic_tests.rs"]
mod automatic_tests;

#[cfg(test)]
#[path = "countdown_tests.rs"]
mod countdown_tests;

#[cfg(test)]
#[path = "registry_tests.rs"]
mod registry_tests;

#[cfg(test)]
#[path = "wait_tests.rs"]
mod wait_tests;
