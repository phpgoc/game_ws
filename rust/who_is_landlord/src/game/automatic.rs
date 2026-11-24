//! 托管计算只持有公开观察；服务、房间和成员状态锁不进入计算线程。

use super::*;
use crate::core::AutomaticTurn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;
use tokio::sync::Semaphore;

const TICK: Duration = Duration::from_millis(350);
const RECHECK: Duration = Duration::from_millis(100);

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
    let base = catch_unwind(AssertUnwindSafe(|| service.room_common_state(&active.key)))
        .ok()
        .flatten()?;
    if !Arc::ptr_eq(&base, &active.common) {
        return None;
    }
    let mut round = active.round.lock().ok()?;
    let status = {
        let base = active.common.lock().ok()?;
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
    let pending_turn = turn.clone();
    let work = async move {
        let permit = slots.acquire_owned().await.ok()?;
        if !is_current(active, &pending_turn).await {
            return None;
        }
        tokio::task::spawn_blocking(move || {
            // 丢弃等待结果不会停止 blocking 工作，许可必须一直跟随计算线程。
            let _permit = permit;
            match catch_unwind(AssertUnwindSafe(|| calculate(&pending_turn))) {
                Ok(action) if pending_turn.accepts(&action) => action,
                _ => {
                    ws_common::tracing::warn!(
                        "invalid or failed who-is-landlord AI; using basic policy"
                    );
                    pending_turn.basic_action()
                }
            }
        })
        .await
        .map_err(|error| {
            ws_common::tracing::warn!(%error, "who-is-landlord AI worker failed");
        })
        .ok()
    };
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => {
                let action = result?;
                return is_current(active, &turn)
                    .await.then_some(PreparedAction { turn, action });
            }
            _ = tokio::time::sleep(RECHECK) => {
                if !is_current(active, &turn).await {
                    return None;
                }
            }
        }
    }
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
    if dispatch.messages.is_empty() {
        return;
    }
    let senders = senders.lock().await;
    for delivery in dispatch.messages {
        if let Some(sender) = senders.get(&delivery.recipient)
            && let Ok(frame) = ws_common::to_text_message(&delivery.payload)
        {
            let _ = sender.send(frame);
        }
    }
}

pub(super) fn start_loop(
    key: String,
    common: Arc<Mutex<CommonGameState>>,
    round: RoundHandle,
    service: Arc<AsyncMutex<RoomService>>,
    senders: SessionSenders,
    states: Registry,
) {
    tokio::spawn(run_loop(
        ActiveRoom {
            key,
            common,
            round,
            service,
        },
        senders,
        states,
        calculation_slots(),
        AutomaticTurn::calculate,
    ));
}

async fn run_loop(
    active: ActiveRoom,
    senders: SessionSenders,
    states: Registry,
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
            } else if status.presence_changed {
                snapshot(service, &active.key, round, &mut dispatch);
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
    if let Ok(mut states) = states.lock()
        && states
            .get(&active.key)
            .is_some_and(|current| Arc::ptr_eq(current, &active.round))
    {
        states.remove(&active.key);
    }
}

#[cfg(test)]
mod tests;
