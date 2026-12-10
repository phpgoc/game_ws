use std::future::pending;

use tokio::sync::{Notify, watch};

use super::*;
use crate::runtime::{
    SessionSendError, lifecycle, runtime_session_sender_channel, runtime_stop_channel,
};
use tokio_tungstenite::tungstenite::Message;

mod cleanup;
mod writer;

#[tokio::test]
async fn task_completion_notifies_a_live_connection() {
    let (sender, receiver) = watch::channel(false);
    let retained = sender.clone();
    spawn(async {}, sender).await.unwrap();
    assert!(*receiver.borrow());
    assert!(
        !retained.is_closed(),
        "the signal must not depend on all senders dropping"
    );
}

#[tokio::test]
async fn task_panic_notifies_and_rejects_subsequent_messages() {
    let (sender, _messages, disconnected) = runtime_session_sender_channel(4);
    let task = spawn(
        async { panic!("injected transport failure") },
        sender.disconnect.clone(),
    );
    assert!(task.await.unwrap_err().is_panic());
    assert!(*disconnected.borrow());
    assert_eq!(
        sender.send(Message::Text("late".into())),
        Err(SessionSendError::Closed)
    );
}

#[tokio::test]
async fn cancelling_a_started_task_notifies_the_connection() {
    let (sender, disconnected) = watch::channel(false);
    let started = std::sync::Arc::new(Notify::new());
    let entering = started.clone();
    let task = spawn(
        async move {
            entering.notify_one();
            pending().await
        },
        sender,
    );
    started.notified().await;
    assert!(!*disconnected.borrow());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(*disconnected.borrow());
}

#[tokio::test]
async fn cancelling_before_the_first_poll_still_notifies_the_connection() {
    let (sender, disconnected) = watch::channel(false);
    let task = spawn(pending(), sender);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(*disconnected.borrow());
}

#[tokio::test]
async fn transport_exit_cancels_work_waiting_for_the_connection() {
    let (sender, mut disconnected) = watch::channel(false);
    let _retained = sender.clone();
    let (_stop, mut signal) = runtime_stop_channel();
    let waiting = tokio::spawn(async move {
        lifecycle::while_connected(pending::<()>(), &mut signal, &mut disconnected).await
    });
    spawn(async {}, sender).await.unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("transport exit must wake pending connection work")
            .unwrap(),
        None
    );
}
