use super::*;
use crate::runtime::{OUTBOUND_QUEUE_CAPACITY, message_queue::message_channel};
use tokio::sync::{mpsc, watch};

const INTERVAL: Duration = Duration::from_secs(20);

#[tokio::test(start_paused = true)]
async fn delayed_heartbeat_does_not_overflow_the_real_outbound_queue() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, mut receiver) = message_channel(OUTBOUND_QUEUE_CAPACITY, 1024, disconnect);
    let task = tokio::spawn(run(sender.clone(), INTERVAL));
    assert_eq!(
        receiver.recv().await.unwrap().message,
        Message::Ping(Vec::new().into())
    );

    for missed in [300, 2, 10_000] {
        // 模拟调度暂停：业务帧已入队且 writer 尚未获得调度，心跳先恢复执行。
        sender
            .send(Message::Text("queued signaling".into()))
            .unwrap();
        tokio::time::advance(INTERVAL * missed + Duration::from_secs(1)).await;
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        assert!(
            !*disconnected.borrow(),
            "scheduler delay must not disconnect a peer"
        );
        assert!(!task.is_finished());
        assert_eq!(
            receiver.try_recv().unwrap().message,
            Message::Text("queued signaling".into())
        );
        assert_eq!(
            receiver.try_recv().unwrap().message,
            Message::Ping(Vec::new().into())
        );
        assert!(
            matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "expired heartbeats must not be replayed"
        );
    }

    // Skip 保持原时钟节拍；补发当前 tick 后不应立即再发，下一次仍在原期限。
    tokio::time::advance(Duration::from_secs(16)).await;
    tokio::task::yield_now().await;
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        receiver.try_recv().unwrap().message,
        Message::Ping(Vec::new().into())
    );

    drop(receiver);
    tokio::time::advance(INTERVAL).await;
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn real_queue_pressure_still_disconnects_the_slow_peer() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, _receiver) = message_channel(OUTBOUND_QUEUE_CAPACITY, 1024, disconnect);
    for _ in 0..OUTBOUND_QUEUE_CAPACITY {
        sender.send(Message::Text("queued".into())).unwrap();
    }
    run(sender, INTERVAL).await;
    assert!(*disconnected.borrow());
}

#[tokio::test(start_paused = true)]
async fn closed_writer_stops_the_heartbeat_task() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, mut receiver) = message_channel(OUTBOUND_QUEUE_CAPACITY, 1024, disconnect);
    let task = tokio::spawn(run(sender, INTERVAL));
    receiver.recv().await.unwrap();
    drop(receiver);
    tokio::time::advance(INTERVAL).await;
    task.await.unwrap();
    assert!(*disconnected.borrow());
}
