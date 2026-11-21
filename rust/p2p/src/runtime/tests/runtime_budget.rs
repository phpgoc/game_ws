use super::*;

#[path = "runtime_budget/websocket.rs"]
mod websocket;

fn budgeted_channel(
    runtime_budget: Arc<Semaphore>,
    capacity: usize,
    connection_bytes: usize,
) -> (Sender, mpsc::Receiver<QueuedMessage>, watch::Receiver<bool>) {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = message_channel(capacity, connection_bytes, disconnect);
    (
        sender.with_runtime_budget(runtime_budget),
        receiver,
        disconnected,
    )
}

#[test]
fn shared_budget_covers_queued_and_in_flight_frames_across_connections() {
    let budget = Arc::new(Semaphore::new(8));
    let (first, mut first_rx, first_closed) = budgeted_channel(Arc::clone(&budget), 4, 16);
    let (second, mut second_rx, second_closed) = budgeted_channel(Arc::clone(&budget), 4, 16);
    first.send(Message::Text("1234".into())).unwrap();
    second
        .clone()
        .send(Message::Binary(vec![0; 4].into()))
        .unwrap();
    let handling = first_rx.try_recv().unwrap();
    assert_eq!(budget.available_permits(), 0);
    assert_eq!(second.send(Message::Text("x".into())), Err(SendError::Full));
    assert!(*second_closed.borrow());
    assert!(!*first_closed.borrow());
    assert_eq!(
        second.budget.available_permits(),
        12,
        "failed shared reservation returns the connection charge"
    );
    drop(second_rx.try_recv().unwrap());
    assert_eq!(
        budget.available_permits(),
        4,
        "dequeued active requests still hold their budget"
    );
    drop(handling);
    assert_eq!(budget.available_permits(), 8);
    first.send(Message::Text("recovery".into())).unwrap();
    drop(first_rx.try_recv().unwrap());
    assert_eq!(budget.available_permits(), 8);
}

#[test]
fn frame_limit_and_closed_receiver_return_both_reservations() {
    let budget = Arc::new(Semaphore::new(16));
    let (sender, receiver, disconnected) = budgeted_channel(Arc::clone(&budget), 1, 16);
    sender.send(Message::Text("1234".into())).unwrap();
    assert_eq!(
        sender.send(Message::Text("5678".into())),
        Err(SendError::Full)
    );
    assert!(*disconnected.borrow());
    assert_eq!(budget.available_permits(), 12);
    assert_eq!(sender.budget.available_permits(), 12);
    drop(receiver);
    assert_eq!(budget.available_permits(), 16);
    assert_eq!(sender.budget.available_permits(), 16);
    let (sender, receiver, disconnected) = budgeted_channel(Arc::clone(&budget), 1, 16);
    drop(receiver);
    assert_eq!(
        sender.send(Message::Text("closed".into())),
        Err(SendError::Closed)
    );
    assert!(*disconnected.borrow());
    assert_eq!(budget.available_permits(), 16);
    assert_eq!(sender.budget.available_permits(), 16);
}

#[tokio::test]
async fn cancelling_a_frame_owner_returns_the_shared_charge() {
    let budget = Arc::new(Semaphore::new(8));
    let (sender, mut receiver, _) = budgeted_channel(Arc::clone(&budget), 1, 8);
    sender.send(Message::Text("12345678".into())).unwrap();
    let frame = receiver.recv().await.unwrap();
    let (started, entered) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _frame = frame;
        started.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    entered.await.unwrap();
    assert_eq!(budget.available_permits(), 0);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(budget.available_permits(), 8);
    assert_eq!(sender.budget.available_permits(), 8);
}

#[test]
fn listener_budgets_and_directions_are_independent() {
    let first = RuntimeBudgets::default();
    let second = RuntimeBudgets::default();
    let permit = Arc::clone(&first.inbound)
        .try_acquire_many_owned(MAX_RUNTIME_BYTES as u32)
        .unwrap();
    assert_eq!(first.inbound.available_permits(), 0);
    assert_eq!(first.outbound.available_permits(), MAX_RUNTIME_BYTES);
    assert_eq!(second.inbound.available_permits(), MAX_RUNTIME_BYTES);
    assert_eq!(second.outbound.available_permits(), MAX_RUNTIME_BYTES);
    drop(permit);
    assert_eq!(first.inbound.available_permits(), MAX_RUNTIME_BYTES);
}
