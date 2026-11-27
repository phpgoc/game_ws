use super::*;
use crate::core::{AutomaticTurn, TurnToken};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Semaphore;

const TICK: Duration = Duration::from_millis(700);
const RECHECK: Duration = Duration::from_millis(100);

#[derive(Clone)]
struct ActiveRoom {
    key: String,
    common: Arc<Mutex<CommonGameState>>,
    round: RoundHandle,
    service: Arc<AsyncMutex<RoomService>>,
    senders: SessionSenders,
    states: Registry,
}

struct Status {
    stopped: bool,
    can_act: bool,
}

impl ActiveRoom {
    fn inspect<T>(
        &self,
        service: &mut RoomService,
        visit: impl FnOnce(&mut RoomService, &mut Round, Status) -> T,
    ) -> Option<T> {
        if !self
            .states
            .lock()
            .ok()?
            .get(&self.key)
            .is_some_and(|round| Arc::ptr_eq(round, &self.round))
        {
            return None;
        }
        let installed = catch_unwind(AssertUnwindSafe(|| service.room_common_state(&self.key)))
            .map_err(|_| ws_common::tracing::error!(key = %self.key, "failed to inspect niangniang room"))
            .ok()??;
        if !Arc::ptr_eq(&installed, &self.common) {
            return None;
        }
        let mut round = self.round.lock().ok()?;
        let status = {
            let base = self.common.lock().ok()?;
            if !base.stop_requested {
                round.sync_presence(&base);
            }
            Status {
                stopped: base.stop_requested,
                can_act: !base.stop_requested
                    && !base.paused
                    && (0..round.core.player_count())
                        .all(|position| base.players.contains_key(&position)),
            }
        };
        Some(visit(service, &mut round, status))
    }

    async fn commit<T>(
        &self,
        visit: impl FnOnce(&mut RoomService, &mut Round, Status, &mut Dispatch) -> T,
    ) -> Option<T> {
        let mut service = self.service.lock().await;
        let mut dispatch = Dispatch::default();
        let result = self.inspect(&mut service, |service, round, status| {
            visit(service, round, status, &mut dispatch)
        })?;
        // 房间和成员锁已释放，服务锁保证状态更新和消息入队的顺序。
        if !dispatch.messages.is_empty() {
            let senders = self.senders.lock().await;
            for delivery in dispatch.messages {
                if let Some(sender) = senders.get(&delivery.recipient)
                    && let Ok(frame) = ws_common::to_text_message(&delivery.payload)
                {
                    let _ = sender.send(frame);
                }
            }
        }
        drop(service);
        Some(result)
    }

    async fn is_current(&self, token: TurnToken) -> bool {
        let mut service = self.service.lock().await;
        self.inspect(&mut service, |_, round, status| {
            status.can_act && round.core.is_current_automatic_turn(token)
        })
        .unwrap_or(false)
    }

    async fn prepare_action(
        &self,
        turn: AutomaticTurn,
        slots: Arc<Semaphore>,
        calculate: impl FnOnce(&AutomaticTurn) -> NiangniangAction + Send + 'static,
    ) -> Option<NiangniangAction> {
        let token = turn.token;
        let work = async {
            let permit = slots.acquire_owned().await.ok()?;
            if !self.is_current(token).await {
                return None;
            }
            tokio::task::spawn_blocking(move || {
                // 取消等待无法结束 blocking 工作，许可跟随计算线程直到退出。
                let _permit = permit;
                match catch_unwind(AssertUnwindSafe(|| calculate(&turn))) {
                    Ok(action) if turn.accepts(&action) => action,
                    _ => {
                        ws_common::tracing::warn!(
                            "invalid or failed niangniang AI; using fallback"
                        );
                        turn.fallback()
                    }
                }
            })
            .await
            .map_err(|error| ws_common::tracing::warn!(%error, "niangniang AI worker failed"))
            .ok()
        };
        tokio::pin!(work);
        loop {
            tokio::select! {
                action = &mut work => return action,
                _ = tokio::time::sleep(RECHECK) => {
                    if !self.is_current(token).await {
                        return None;
                    }
                }
            }
        }
    }

    async fn apply_action(&self, token: TurnToken, action: NiangniangAction) -> bool {
        self.commit(|service, round, status, dispatch| {
            if !status.can_act {
                return false;
            }
            let acted = round.core.apply_automatic_action(token, action);
            if acted {
                settle(service, &self.key, round);
            }
            if acted || round.snapshot_pending {
                snapshot(service, &self.key, round, dispatch);
            }
            acted
        })
        .await
        .unwrap_or(false)
    }

    async fn run(
        self,
        slots: Arc<Semaphore>,
        calculate: impl Fn(&AutomaticTurn) -> NiangniangAction + Clone + Send + 'static,
    ) {
        loop {
            tokio::time::sleep(TICK).await;
            let tick = self
                .commit(|service, round, status, dispatch| {
                    if status.stopped {
                        service.clear_room_game_state_if_same(&self.key, &self.common);
                        service.broadcast_connected(
                            &self.key,
                            WsCode::GAME_OVER as i32,
                            (),
                            dispatch,
                        );
                        return (true, None);
                    }
                    let turn = if status.can_act {
                        round.core.prepare_automatic_turn()
                    } else {
                        None
                    };
                    if status.can_act && turn.is_none() && round.snapshot_pending {
                        snapshot(service, &self.key, round, dispatch);
                    }
                    (false, turn)
                })
                .await;
            let Some((false, turn)) = tick else { break };
            if let Some(turn) = turn {
                let token = turn.token;
                if let Some(action) = self
                    .prepare_action(turn, Arc::clone(&slots), calculate.clone())
                    .await
                {
                    self.apply_action(token, action).await;
                }
            }
        }
        if let Ok(mut states) = self.states.lock()
            && states
                .get(&self.key)
                .is_some_and(|round| Arc::ptr_eq(round, &self.round))
        {
            states.remove(&self.key);
        }
    }
}

fn calculation_slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| {
        let count = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 8);
        Arc::new(Semaphore::new(count))
    }))
}

pub(super) fn start_loop(
    key: String,
    common: Arc<Mutex<CommonGameState>>,
    round: RoundHandle,
    service: Arc<AsyncMutex<RoomService>>,
    senders: SessionSenders,
    states: Registry,
) {
    let active = ActiveRoom {
        key,
        common,
        round,
        service,
        senders,
        states,
    };
    tokio::spawn(active.run(calculation_slots(), AutomaticTurn::calculate));
}

#[cfg(test)]
mod tests;
