use super::*;
use crate::core::{AutomaticTurn, TurnToken};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Semaphore;

const TICK: Duration = Duration::from_millis(700);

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
        let installed = service.room_common_state(&self.key)?;
        if !Arc::ptr_eq(&installed, &self.common) {
            return None;
        }
        // 其他房间的请求可能已清除损坏索引；当前实例仍须交由监督层终止。
        // 先确认房间身份，再检查锁，避免旧局中毒状态影响同名新局。
        let mut round = self.round.lock().expect("niangniang round lock");
        let base = self.common.lock().expect("niangniang common state lock");
        if !self
            .states
            .lock()
            .expect("niangniang registry lock")
            .get(&self.key)
            .is_some_and(|round| Arc::ptr_eq(round, &self.round))
        {
            return None;
        }
        let status = {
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
        drop(base);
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
        if let Err(error) = ws_common::deliver_dispatch(dispatch, &self.senders).await {
            ws_common::tracing::warn!(?error, "game event delivery failed");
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
        let fallback = turn.fallback();
        let ws_common::AutomaticCalculation::Current(action) =
            ws_common::calculate_automatic_action(
                slots,
                || self.is_current(token),
                move || {
                    let action = calculate(&turn);
                    if turn.accepts(&action) {
                        Some(action)
                    } else {
                        ws_common::tracing::warn!("invalid niangniang AI action; using fallback");
                        None
                    }
                },
            )
            .await
        else {
            return None;
        };
        Some(action.unwrap_or(fallback))
    }

    async fn apply_action(&self, token: TurnToken, action: NiangniangAction) -> bool {
        self.commit(|service, round, status, dispatch| {
            if !status.can_act {
                return false;
            }
            let acted = round.core.apply_automatic_action(token, action);
            if acted {
                round.sync_presence(&self.common.lock().unwrap());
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
                        round.take_over_expired_turn(service, &self.key, dispatch);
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
    guard: ws_common::GameLoopGuard,
) {
    let pending = ws_common::GameLoopRegistration::new(key.clone(), &round, &states);
    let supervisor_service = Arc::clone(&service);
    let supervisor_senders = Arc::clone(&senders);
    let active = ActiveRoom {
        key,
        common,
        round,
        service,
        senders,
        states,
    };
    guard.spawn(
        supervisor_service,
        supervisor_senders,
        pending.run(active.run(calculation_slots(), AutomaticTurn::calculate)),
    );
}

#[cfg(test)]
mod tests;
