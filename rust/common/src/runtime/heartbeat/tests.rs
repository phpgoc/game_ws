use super::*;
use crate::runtime::{SessionSendError, runtime_session_sender_channel as session_sender_channel};
use tokio::sync::mpsc;

const INTERVAL: Duration = Duration::from_secs(20);

#[tokio::test(start_paused = true)]
async fn delayed_runtime_sends_one_current_heartbeat_and_preserves_the_next_deadline() {
    let (sender, mut receiver, disconnected) = session_sender_channel(4);
    let started = tokio::time::Instant::now();
    let task = tokio::spawn(run(sender, INTERVAL));
    assert_eq!(
        receiver.recv().await.unwrap().message,
        Message::Ping(Vec::new().into())
    );
    assert_eq!(tokio::time::Instant::now(), started);
    for missed in [2, 300, 10_000] {
        tokio::time::advance(INTERVAL * missed + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            receiver.try_recv().unwrap().message,
            Message::Ping(Vec::new().into())
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(!*disconnected.borrow(), "missed {missed} heartbeats");
    }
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
async fn slow_connection_still_disconnects_when_its_queue_is_actually_full() {
    let (sender, mut receiver, disconnected) = session_sender_channel(1);
    let heartbeat_sender = sender.clone();
    let task = tokio::spawn(run(heartbeat_sender, INTERVAL));
    tokio::task::yield_now().await;
    tokio::time::advance(INTERVAL).await;
    task.await.unwrap();
    assert!(*disconnected.borrow());
    assert_eq!(
        sender.send(Message::Text("late".into())),
        Err(SessionSendError::Closed)
    );
    assert_eq!(
        receiver.recv().await.unwrap().message,
        Message::Ping(Vec::new().into())
    );
}

#[tokio::test(start_paused = true)]
async fn heartbeat_stops_after_receiver_is_dropped() {
    let (sender, mut receiver, _) = session_sender_channel(4);
    let task = tokio::spawn(run(sender, INTERVAL));
    receiver.recv().await.unwrap();
    drop(receiver);
    tokio::time::advance(INTERVAL).await;
    task.await.unwrap();
}
