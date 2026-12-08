use super::*;
use std::future::pending;
use tokio::sync::Notify;

mod writer;

#[tokio::test]
async fn task_completion_notifies_with_other_signal_owners_still_alive() {
    let (disconnect, disconnected) = watch::channel(false);
    spawn(async {}, disconnect.clone()).await.unwrap();
    assert!(*disconnected.borrow());
    assert!(!disconnect.is_closed());
}

#[tokio::test]
async fn cancelling_before_the_first_poll_notifies_the_connection() {
    let (disconnect, disconnected) = watch::channel(false);
    let task = spawn(pending(), disconnect.clone());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(*disconnected.borrow());
}

#[tokio::test]
async fn cancelling_a_running_task_notifies_the_connection() {
    let (disconnect, disconnected) = watch::channel(false);
    let entered = std::sync::Arc::new(Notify::new());
    let entering = entered.clone();
    let task = spawn(
        async move {
            entering.notify_one();
            pending().await
        },
        disconnect.clone(),
    );
    entered.notified().await;
    assert!(!*disconnected.borrow());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(*disconnected.borrow());
}
