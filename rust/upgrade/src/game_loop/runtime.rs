//! 牌局变更及其消息入队由同一段服务锁串行化。

use super::*;
use std::collections::HashMap;
use tokio::sync::Semaphore;

struct Loop {
    key: String,
    state: UpgradeStateHandle,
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
    state: UpgradeStateHandle,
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
    fn status(&self) -> (bool, bool, UpgradePhase) {
        let state = self.state.lock().unwrap();
        let base = state.base.lock().unwrap();
        (base.stop_requested(), base.paused, state.phase)
    }

    async fn step(&self) -> Step {
        self.step_with_play(
            automatic_play::calculation_slots(),
            UpgradeGameState::choose_timeout_play,
        )
        .await
    }

    async fn step_with_play(
        &self,
        slots: Arc<Semaphore>,
        calculate: impl FnOnce(&UpgradeGameState, usize) -> Option<Vec<i32>> + Send + 'static,
    ) -> Step {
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
        let play_time = self
            .configs
            .get(KEY_PLAY_TIME)
            .copied()
            .unwrap_or(30)
            .max(1) as u32;
        match phase {
            UpgradePhase::Deal => {
                let delay = {
                    let state = self.state.lock().unwrap();
                    deal_step_delay(&self.configs, state.round_index, state.total_deal_count)
                };
                let dispatch = build_deal_dispatch(&self.key, &self.state, &room, &self.configs);
                deliver(dispatch, &self.senders).await;
                Step::Wait(delay)
            }
            UpgradePhase::Bury => {
                let dispatch = timeout_bury_dispatch(&self.key, &self.state, &room, play_time);
                deliver(dispatch, &self.senders).await;
                Step::Wait(Duration::from_secs(1))
            }
            UpgradePhase::Play => {
                let away_time = self.configs.get(KEY_AWAY_TIME).copied().unwrap_or(5).max(1) as u32;
                let prepared = automatic_play::prepare(&self.state, play_time, away_time);
                drop(room);
                if let Some((turn, snapshot)) = prepared {
                    self.automatic_play(turn, snapshot, slots, calculate, play_time)
                        .await;
                }
                Step::Wait(Duration::from_secs(1))
            }
            UpgradePhase::Settlement => Step::Settle(Duration::from_secs(
                self.configs
                    .get(KEY_SETTLEMENT_TIME)
                    .copied()
                    .unwrap_or(3)
                    .max(1) as u64,
            )),
            UpgradePhase::Start => Step::Stop,
        }
        // room 在所有消息入队后释放；策略内的同步牌局锁不跨越 await。
    }

    async fn is_current_play(&self, turn: automatic_play::Turn) -> bool {
        let room = self.service.lock().await;
        room_uses_common_state(&room, &self.key, &self.common) && turn.matches(&self.state)
    }

    async fn automatic_play(
        &self,
        turn: automatic_play::Turn,
        snapshot: UpgradeGameState,
        slots: Arc<Semaphore>,
        calculate: impl FnOnce(&UpgradeGameState, usize) -> Option<Vec<i32>> + Send + 'static,
        play_time: u32,
    ) {
        let work = async {
            let permit = slots.acquire_owned().await.ok()?;
            if !self.is_current_play(turn).await {
                return None;
            }
            let cards = tokio::task::spawn_blocking(move || {
                // 房间提前离开时，仍由计算线程持有许可直到计算结束。
                let _permit = permit;
                calculate(&snapshot, turn.position())
            })
            .await
            .unwrap_or_else(|error| {
                ws_common::tracing::warn!(%error, "upgrade automatic play calculation failed");
                None
            });
            Some(cards)
        };
        tokio::pin!(work);
        let cards = loop {
            tokio::select! {
                result = &mut work => {
                    let Some(cards) = result else { return };
                    break cards;
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    if !self.is_current_play(turn).await {
                        return;
                    }
                }
            }
        };
        let room = self.service.lock().await;
        if room_uses_common_state(&room, &self.key, &self.common) {
            let dispatch =
                automatic_play::apply(&self.key, &self.state, &room, play_time, turn, cards);
            deliver(dispatch, &self.senders).await;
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
        if phase != UpgradePhase::Settlement {
            return Some(Duration::ZERO);
        }
        let (advanced, snapshot) = {
            let mut state = self.state.lock().unwrap();
            let advanced = state.advance_after_settlement().unwrap_or(false);
            if !advanced {
                state.reset_to_lobby();
            }
            (advanced, state.snapshot())
        };
        let mut dispatch = Dispatch::default();
        if advanced {
            room.broadcast(
                &self.key,
                WsCode::START as i32,
                serde_json::json!({}),
                &mut dispatch,
            );
            room.broadcast(
                &self.key,
                WsCode::TABLE_SNAPSHOT as i32,
                snapshot,
                &mut dispatch,
            );
        } else {
            build_lobby_dispatch(&self.key, &room, snapshot, &mut dispatch);
            room.clear_room_game_state_if_same(&self.key, &self.common);
            remove_registered_state_if_same(&self.states, &self.key, &self.state);
        }
        deliver(dispatch, &self.senders).await;
        advanced.then_some(Duration::from_secs(1))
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

#[cfg(test)]
#[path = "automatic_play_tests.rs"]
mod automatic_play_tests;
