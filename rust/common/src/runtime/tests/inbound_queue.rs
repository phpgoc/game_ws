use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;

use super::{SendError, channel};

#[path = "inbound_queue/websocket.rs"]
mod websocket;

#[path = "inbound_queue/cleanup_budget.rs"]
mod cleanup_budget;

#[test]
fn queued_frames_share_a_runtime_byte_budget_until_handling_finishes() {
    let total_budget = Arc::new(Semaphore::new(8));
    let (first, mut first_rx) = channel(4, Arc::clone(&total_budget));
    let (second, mut second_rx) = channel(4, Arc::clone(&total_budget));

    first.try_send(Message::Text("1234".into())).unwrap();
    second.try_send(Message::Binary(vec![0; 4].into())).unwrap();
    assert_eq!(total_budget.available_permits(), 0);

    assert_eq!(
        second.try_send(Message::Text("x".into())),
        Err(SendError::Full),
        "one slow connection must not exceed the shared server queue budget"
    );
    assert_eq!(total_budget.available_permits(), 0);

    let in_flight = first_rx.try_recv().unwrap();
    drop(second_rx.try_recv().unwrap());
    assert_eq!(
        total_budget.available_permits(),
        4,
        "receiving a frame must retain its charge until request handling ends"
    );
    drop(in_flight);
    assert_eq!(total_budget.available_permits(), 8);

    second.try_send(Message::Text("recovery".into())).unwrap();
    assert_eq!(
        second_rx.try_recv().unwrap().message,
        Message::Text("recovery".into())
    );
    assert_eq!(total_budget.available_permits(), 8);
}

#[test]
fn a_connection_cannot_exceed_its_own_byte_budget() {
    let total_budget = Arc::new(Semaphore::new(2 * 1024 * 1024));
    let (sender, _receiver) = channel(4, total_budget);

    sender
        .try_send(Message::Text("x".repeat(1024 * 1024).into()))
        .unwrap();
    assert_eq!(
        sender.try_send(Message::Text("y".into())),
        Err(SendError::Full)
    );
}

#[test]
fn queue_overflow_and_receiver_drop_return_reserved_bytes() {
    let total_budget = Arc::new(Semaphore::new(16));
    let (sender, receiver) = channel(1, Arc::clone(&total_budget));
    sender.try_send(Message::Text("1234".into())).unwrap();
    assert_eq!(
        sender.try_send(Message::Text("5678".into())),
        Err(SendError::Full)
    );
    assert_eq!(total_budget.available_permits(), 12);
    drop(receiver);
    assert_eq!(total_budget.available_permits(), 16);
    assert_eq!(
        sender.try_send(Message::Text("after drop".into())),
        Err(SendError::Closed)
    );
    assert_eq!(total_budget.available_permits(), 16);
    assert_eq!(
        sender.connection_budget.available_permits(),
        super::MAX_CONNECTION_BYTES
    );
}

#[tokio::test]
async fn cancelling_request_handling_returns_its_budget() {
    let total_budget = Arc::new(Semaphore::new(8));
    let (sender, mut receiver) = channel(1, Arc::clone(&total_budget));
    sender.try_send(Message::Text("12345678".into())).unwrap();
    let frame = receiver.recv().await.unwrap();
    let (started, entered) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _frame = frame;
        started.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    entered.await.unwrap();
    assert_eq!(total_budget.available_permits(), 0);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(total_budget.available_permits(), 8);
}
