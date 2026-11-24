//! 牌局变更及其消息入队由同一段服务锁串行化。

use super::*;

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
) {
    tokio::spawn(async move {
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
    });
}

impl Loop {
    fn status(&self) -> (bool, bool, TractorPhase) {
        let state = self.state.lock().unwrap();
        let base = state.base.lock().unwrap();
        (base.stop_requested(), base.paused, state.phase)
    }

    async fn step(&self) -> Step {
        let room = self.service.lock().await;
        if !room_uses_common_state(&room, &self.key, &self.common) {
            return Step::Stop;
        }
        let (stopped, paused, phase) = self.status();
        if stopped {
            return Step::Stop;
        }
        if paused {
            return Step::Wait(Duration::from_secs(1));
        }
        match phase {
            TractorPhase::Deal => {
                let delay = deal_step_delay(&self.configs, &self.state.lock().unwrap());
                let dispatch = build_deal_dispatch(&self.key, &room, &self.state, &self.configs);
                deliver(dispatch, &self.senders).await;
                Step::Wait(delay)
            }
            TractorPhase::Bury | TractorPhase::Play => {
                let position = timed_out_human_position(&self.state.lock().unwrap(), phase);
                let member = position
                    .filter(|position| position_has_active_membership(&room, &self.key, *position));
                let dispatch = if phase == TractorPhase::Bury {
                    build_auto_bury_dispatch(&self.key, &room, &self.state, &self.configs, member)
                } else {
                    build_auto_dispatch(&self.key, &room, &self.state, &self.configs, member)
                };
                let delay = action_loop_delay(&self.configs, &self.state.lock().unwrap());
                deliver(dispatch, &self.senders).await;
                Step::Wait(delay)
            }
            TractorPhase::Settlement => {
                Step::Settle(Duration::from_secs(settlement_time(&self.configs)))
            }
            _ => Step::Wait(Duration::from_secs(1)),
        }
    }

    async fn finish_settlement(&self) -> Option<Duration> {
        let mut room = self.service.lock().await;
        if !room_uses_common_state(&room, &self.key, &self.common) {
            return None;
        }
        let (stopped, paused, phase) = self.status();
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

    async fn run(self) {
        loop {
            let delay = match self.step().await {
                Step::Stop => break,
                Step::Wait(delay) => delay,
                Step::Settle(delay) => {
                    if sleep_or_stop(&self.state, delay).await {
                        break;
                    }
                    let Some(delay) = self.finish_settlement().await else {
                        break;
                    };
                    delay
                }
            };
            if sleep_or_stop(&self.state, delay).await {
                break;
            }
        }
        self.service
            .lock()
            .await
            .clear_room_game_state_if_same(&self.key, &self.common);
        remove_registered_state_if_same(&self.states, &self.key, &self.state);
    }
}

#[cfg(test)]
#[path = "settlement_tests.rs"]
mod tests;
