use super::*;
use crate::runtime::outbound::write_messages;
use futures_util::Sink;
use std::{
    io,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll},
    time::Duration,
};

#[path = "message_queue/serialization.rs"]
mod serialization;
#[path = "message_queue/shared.rs"]
mod shared;
#[path = "message_queue/websocket.rs"]
mod websocket;

#[tokio::test]
async fn in_flight_message_keeps_its_budget_until_dropped() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, mut receiver) = message_channel(4, 8, disconnect);
    sender.send(Message::Text("12345678".into())).unwrap();
    let writing = receiver.recv().await.unwrap();
    assert_eq!(sender.budget.available_permits(), 0);
    assert_eq!(
        sender.send(Message::Text("x".into())),
        Err(SessionSendError::Full)
    );
    assert!(*disconnected.borrow());
    drop(writing);
    assert_eq!(sender.budget.available_permits(), 8);
}

#[test]
fn cloned_senders_share_one_budget_and_overflow_latches_disconnect() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, mut receiver) = message_channel(4, 8, disconnect);
    let clone = sender.clone();
    sender.send(Message::Text("1234".into())).unwrap();
    clone.send(Message::Binary(vec![0; 4].into())).unwrap();
    assert_eq!(sender.budget.available_permits(), 0);
    assert_eq!(
        clone.send(Message::Text("x".into())),
        Err(SessionSendError::Full)
    );
    assert!(*disconnected.borrow());
    drop(receiver.try_recv().unwrap());
    assert_eq!(
        sender.send(Message::Ping(Vec::new().into())),
        Err(SessionSendError::Closed)
    );
    drop(receiver);
    assert_eq!(sender.budget.available_permits(), 8);
}

#[test]
fn frame_count_overflow_returns_its_byte_reservation() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = message_channel(1, 8, disconnect);
    sender.send(Message::Text("1234".into())).unwrap();
    assert_eq!(
        sender.send(Message::Text("5678".into())),
        Err(SessionSendError::Full)
    );
    assert_eq!(sender.budget.available_permits(), 4);
    assert!(*disconnected.borrow());
    drop(receiver);
    assert_eq!(sender.budget.available_permits(), 8);
}

#[test]
fn oversized_message_rejection_does_not_consume_budget() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, _receiver) = message_channel(4, 8, disconnect);
    assert_eq!(
        sender.send(Message::Text("123456789".into())),
        Err(SessionSendError::Full)
    );
    assert_eq!(sender.budget.available_permits(), 8);
    assert!(*disconnected.borrow());
}

#[test]
fn receiver_drop_releases_all_queued_bytes() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = message_channel(4, 8, disconnect);
    sender.send(Message::Text("12345678".into())).unwrap();
    drop(receiver);
    assert_eq!(sender.budget.available_permits(), 8);
    assert_eq!(
        sender.send(Message::Text("x".into())),
        Err(SessionSendError::Closed)
    );
    assert_eq!(sender.budget.available_permits(), 8);
    assert!(*disconnected.borrow());
}

struct TestSink {
    stall: bool,
    fail: bool,
    written: Arc<AtomicUsize>,
}

impl Sink<Message> for TestSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
        self.written.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.stall {
            Poll::Pending
        } else if self.fail {
            Poll::Ready(Err(io::Error::other("test write failure")))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }
}

async fn assert_writer_releases_budget(stall: bool, fail: bool) {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = message_channel(4, 8, disconnect.clone());
    sender.send(Message::Text("1234".into())).unwrap();
    sender.send(Message::Text("5678".into())).unwrap();
    let budget = Arc::clone(&sender.budget);
    let written = Arc::new(AtomicUsize::new(0));
    let expected = if stall || fail { 1 } else { 2 };
    drop(sender);
    tokio::time::timeout(
        Duration::from_secs(1),
        write_messages(
            TestSink {
                stall,
                fail,
                written: Arc::clone(&written),
            },
            receiver,
            disconnect,
            Duration::from_millis(25),
        ),
    )
    .await
    .expect("writer must finish and release queued and in-flight budgets");
    assert_eq!(budget.available_permits(), 8);
    assert_eq!(written.load(Ordering::SeqCst), expected);
    assert_eq!(*disconnected.borrow(), stall || fail);
}

#[tokio::test]
async fn successful_writer_returns_all_reserved_bytes() {
    assert_writer_releases_budget(false, false).await;
}

#[tokio::test]
async fn failed_writer_returns_in_flight_and_queued_bytes() {
    assert_writer_releases_budget(false, true).await;
}

#[tokio::test]
async fn write_timeout_returns_in_flight_and_queued_bytes() {
    assert_writer_releases_budget(true, false).await;
}

#[tokio::test]
async fn cancelled_writer_returns_in_flight_and_queued_bytes() {
    let (disconnect, _) = watch::channel(false);
    let (sender, receiver) = message_channel(4, 8, disconnect.clone());
    sender.send(Message::Text("1234".into())).unwrap();
    sender.send(Message::Text("5678".into())).unwrap();
    let written = Arc::new(AtomicUsize::new(0));
    let writer = tokio::spawn(write_messages(
        TestSink {
            stall: true,
            fail: false,
            written: Arc::clone(&written),
        },
        receiver,
        disconnect,
        Duration::from_secs(60),
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        while written.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        sender.budget.available_permits(),
        0,
        "active write retains its budget"
    );
    writer.abort();
    assert!(writer.await.unwrap_err().is_cancelled());
    assert_eq!(sender.budget.available_permits(), 8);
}
