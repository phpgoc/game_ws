use super::*;
use crate::runtime::lifecycle::while_connected;

#[derive(Clone, Copy, Debug)]
enum Cancellation {
    Disconnect,
    Stop,
    DropDisconnect,
    DropStop,
    Live,
    FalseUpdate,
}

#[tokio::test]
async fn ready_work_rechecks_cancellation_before_returning_acquired_locks() {
    for cancellation in [
        Cancellation::Disconnect,
        Cancellation::Stop,
        Cancellation::DropDisconnect,
        Cancellation::DropStop,
        Cancellation::Live,
        Cancellation::FalseUpdate,
    ] {
        let room = Mutex::new(());
        let handler = Mutex::new(());
        let (stop, mut signal) = runtime_stop_channel();
        let (disconnect, mut disconnected) = tokio::sync::watch::channel(false);
        let mut stop = Some(stop);
        let mut disconnect = Some(disconnect);
        let work = async {
            let room = room.lock().await;
            let handler = handler.lock().await;
            // 确定在 select 的取消分支检查之后、工作分支返回同一次 poll 时变更。
            match cancellation {
                Cancellation::Disconnect => {
                    disconnect.as_ref().unwrap().send_replace(true);
                }
                Cancellation::Stop => stop.as_ref().unwrap().stop(),
                Cancellation::FalseUpdate => {
                    disconnect.as_ref().unwrap().send_replace(false);
                }
                _ => {}
            }
            if matches!(cancellation, Cancellation::DropDisconnect) {
                drop(disconnect.take());
            }
            if matches!(cancellation, Cancellation::DropStop) {
                drop(stop.take());
            }
            (room, handler)
        };
        let completed = while_connected(work, &mut signal, &mut disconnected).await;
        if matches!(cancellation, Cancellation::Live | Cancellation::FalseUpdate) {
            assert!(
                completed.is_some(),
                "live work must still complete: {cancellation:?}"
            );
            assert!(room.try_lock().is_err());
            assert!(handler.try_lock().is_err());
        } else {
            assert!(
                completed.is_none(),
                "completed work cannot outlive cancellation: {cancellation:?}"
            );
        }
        drop(completed);
        assert!(room.try_lock().is_ok(), "room released: {cancellation:?}");
        assert!(
            handler.try_lock().is_ok(),
            "handler released: {cancellation:?}"
        );
    }
}
