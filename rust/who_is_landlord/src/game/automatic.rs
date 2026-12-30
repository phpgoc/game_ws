//! 托管计算只持有公开观察；服务、房间和成员状态锁不进入计算线程。

use super::*;
use crate::core::AutomaticTurn;
use std::time::Duration;
use tokio::sync::Semaphore;

const TICK: Duration = Duration::from_millis(350);

struct PreparedAction {
    turn: AutomaticTurn,
    action: WhoIsLandlordAction,
}

struct Status {
    stopped: bool,
    paused: bool,
    presence_changed: bool,
}

#[derive(Clone)]
struct ActiveRoom {
    key: String,
    common: Arc<Mutex<CommonGameState>>,
    round: RoundHandle,
    service: Arc<AsyncMutex<RoomService>>,
    states: Registry,
}

fn calculation_slots() -> Arc<Semaphore> {
    static SLOTS: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| {
        let count = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 8);
        Arc::new(Semaphore::new(count))
    }))
}

async fn with_current_round<T>(
    active: &ActiveRoom,
    visit: impl FnOnce(&mut RoomService, &mut Round, Status) -> T,
) -> Option<T> {
    let mut service = active.service.lock().await;
    inspect_current_round(active, &mut service, visit)
}

fn inspect_current_round<T>(
    active: &ActiveRoom,
    service: &mut RoomService,
    visit: impl FnOnce(&mut RoomService, &mut Round, Status) -> T,
) -> Option<T> {
    let base = service.room_common_state(&active.key)?;
    if !Arc::ptr_eq(&base, &active.common) {
        return None;
    }
    let mut round = active.round.lock().expect("who_is_landlord round lock");
    let status = {
        let base = active
            .common
            .lock()
            .expect("who_is_landlord common state lock");
        // 先检查当前实例的锁，再确认索引；被提前清索引的损坏房间仍须交给监督层。
        if !active
            .states
            .lock()
            .expect("who_is_landlord registry lock")
            .get(&active.key)
            .is_some_and(|round| Arc::ptr_eq(round, &active.round))
        {
            return None;
        }
        round.sync_presence(&base);
        Status {
            stopped: base.stop_requested,
            paused: base.paused,
            presence_changed: round.snapshot_pending,
        }
    };
    // 回调可能再读取 common，因此此处不携带成员状态锁。
    Some(visit(service, &mut round, status))
}

async fn commit_with_current_round<T>(
    active: &ActiveRoom,
    senders: &SessionSenders,
    visit: impl FnOnce(&mut RoomService, &mut Round, Status) -> (T, Dispatch),
) -> Option<T> {
    let mut service = active.service.lock().await;
    let (result, dispatch) = inspect_current_round(active, &mut service, visit)?;
    // 同步牌局锁已释放；服务锁仍串行化状态提交和有界消息入队。
    deliver(senders, dispatch).await;
    drop(service);
    Some(result)
}

async fn is_current(active: &ActiveRoom, turn: &AutomaticTurn) -> bool {
    with_current_round(active, |_, round, status| {
        !status.stopped && !status.paused && round.core.is_current_automatic_turn(turn)
    })
    .await
    .unwrap_or(false)
}

async fn prepare_with(
    active: &ActiveRoom,
    turn: AutomaticTurn,
    slots: Arc<Semaphore>,
    calculate: impl FnOnce(&AutomaticTurn) -> WhoIsLandlordAction + Send + 'static,
) -> Option<PreparedAction> {
    let observation = turn.clone();
    let ws_common::AutomaticCalculation::Current(action) = ws_common::calculate_automatic_action(
        slots,
        || is_current(active, &turn),
        move || {
            let action = calculate(&observation);
            if observation.accepts(&action) {
                Some(action)
            } else {
                ws_common::tracing::warn!("invalid who-is-landlord AI action; using fallback");
                None
            }
        },
    )
    .await
    else {
        return None;
    };
    if !is_current(active, &turn).await {
        return None;
    }
    let action = action.unwrap_or_else(|| turn.timeout_action());
    Some(PreparedAction { turn, action })
}

async fn apply_prepared(
    active: &ActiveRoom,
    prepared: &PreparedAction,
    senders: &SessionSenders,
) -> bool {
    commit_with_current_round(active, senders, |service, round, status| {
        let mut dispatch = Dispatch::default();
        let acted = !status.stopped
            && !status.paused
            && round
                .core
                .apply_automatic_action(&prepared.turn, prepared.action.clone());
        if acted {
            round.sync_presence(&active.common.lock().unwrap());
            settle(service, &active.key, round);
        }
        if !status.stopped && (acted || status.presence_changed) {
            snapshot(service, &active.key, round, &mut dispatch);
        }
        (acted, dispatch)
    })
    .await
    .unwrap_or(false)
}

async fn deliver(senders: &SessionSenders, dispatch: Dispatch) {
    if let Err(error) = ws_common::deliver_dispatch(dispatch, senders).await {
        ws_common::tracing::warn!(?error, "game event delivery failed");
    }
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
    guard.spawn(
        Arc::clone(&service),
        Arc::clone(&senders),
        pending.run(run_loop(
            ActiveRoom {
                key,
                common,
                round,
                service,
                states,
            },
            senders,
            calculation_slots(),
            AutomaticTurn::calculate,
        )),
    );
}

async fn run_loop(
    active: ActiveRoom,
    senders: SessionSenders,
    slots: Arc<Semaphore>,
    calculate: impl Fn(&AutomaticTurn) -> WhoIsLandlordAction + Clone + Send + 'static,
) {
    loop {
        tokio::time::sleep(TICK).await;
        let tick = commit_with_current_round(&active, &senders, |service, round, status| {
            let mut dispatch = Dispatch::default();
            if status.stopped {
                service.clear_room_game_state_if_same(&active.key, &active.common);
                service.broadcast_connected(
                    &active.key,
                    WsCode::GAME_OVER as i32,
                    (),
                    &mut dispatch,
                );
            } else {
                round.take_over_expired_turn(service, &active.key, &mut dispatch);
                if round.snapshot_pending {
                    snapshot(service, &active.key, round, &mut dispatch);
                }
            }
            let turn = if status.stopped || status.paused {
                None
            } else {
                round.core.prepare_automatic_turn()
            };
            ((status.stopped, turn), dispatch)
        })
        .await;
        let Some((stopped, turn)) = tick else {
            break;
        };
        if stopped {
            break;
        }
        if let Some(turn) = turn
            && let Some(prepared) =
                prepare_with(&active, turn, Arc::clone(&slots), calculate.clone()).await
        {
            apply_prepared(&active, &prepared, &senders).await;
        }
    }
    if let Ok(mut states) = active.states.lock()
        && states
            .get(&active.key)
            .is_some_and(|current| Arc::ptr_eq(current, &active.round))
    {
        states.remove(&active.key);
    }
}

#[cfg(test)]
mod tests;
