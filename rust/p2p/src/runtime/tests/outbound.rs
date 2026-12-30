use super::message_channel as outbound_channel;
use super::*;
use crate::runtime::outbound::write_messages;
use crate::runtime::{MAX_OUTBOUND_BYTES, OUTBOUND_QUEUE_CAPACITY};
use futures_util::Sink;
use std::{
    io,
    pin::Pin,
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

fn channel() -> (Sender, mpsc::Receiver<QueuedMessage>) {
    let (disconnect, _disconnected) = watch::channel(false);
    outbound_channel(OUTBOUND_QUEUE_CAPACITY, MAX_OUTBOUND_BYTES, disconnect)
}

#[test]
fn stop_blocks_new_requests_but_preserves_already_committed_notifications() {
    for close_stop_channel in [false, true] {
        let (disconnect, disconnected) = watch::channel(false);
        let (sender, mut receiver) = outbound_channel(4, 16, disconnect);
        let total = Arc::new(Semaphore::new(16));
        let (stop, signal) = watch::channel(false);
        let sender = sender
            .with_runtime_budget(total.clone())
            .with_stop_signal(signal);
        let clone = sender.clone();
        stop.send_replace(false);
        assert!(
            sender.can_process_requests(),
            "false updates are not stop requests"
        );
        sender.send(Message::Text("ready".into())).unwrap();
        drop(receiver.try_recv().unwrap());
        if close_stop_channel {
            drop(stop);
        } else {
            stop.send_replace(true);
        }
        assert!(!clone.can_process_requests());
        assert_eq!(clone.send(Message::Text("committed".into())), Ok(()));
        assert!(!*disconnected.borrow());
        assert_eq!(
            receiver.try_recv().unwrap().message,
            Message::Text("committed".into())
        );
        assert!(receiver.try_recv().is_err());
        assert_eq!(sender.budget.available_permits(), 16);
        assert_eq!(total.available_permits(), 16);
    }
}

#[test]
fn outbound_queue_rejects_more_than_sixty_four_frames() {
    let (sender, _receiver) = channel();
    for _ in 0..64 {
        sender.send(Message::Ping(Vec::new().into())).unwrap();
    }
    assert!(
        sender.send(Message::Ping(Vec::new().into())).is_err(),
        "slow receivers must not accumulate unlimited small frames"
    );
}

#[test]
fn outbound_queue_rejects_more_than_four_mebibytes() {
    let (sender, _receiver) = channel();
    for _ in 0..4 {
        sender
            .send(Message::Text("x".repeat(1024 * 1024).into()))
            .unwrap();
    }
    assert!(
        sender.send(Message::Text("x".into())).is_err(),
        "large signaling frames must also have a byte budget"
    );
}

#[tokio::test]
async fn dequeued_frame_keeps_its_byte_budget_until_written_or_dropped() {
    let (sender, mut receiver) = channel();
    for _ in 0..4 {
        sender
            .send(Message::Text("x".repeat(1024 * 1024).into()))
            .unwrap();
    }
    let _writing = receiver.recv().await.unwrap();
    assert!(
        sender.send(Message::Text("x".into())).is_err(),
        "dequeueing a stalled write must not release its memory budget"
    );
}

#[test]
fn dropping_queued_messages_returns_their_byte_budget() {
    let (sender, mut receiver) = channel();
    sender
        .send(Message::Text("x".repeat(MAX_OUTBOUND_BYTES).into()))
        .unwrap();
    assert_eq!(sender.budget.available_permits(), 0);
    drop(receiver.try_recv().unwrap());
    assert_eq!(sender.budget.available_permits(), MAX_OUTBOUND_BYTES);
    sender
        .send(Message::Text("y".repeat(MAX_OUTBOUND_BYTES).into()))
        .unwrap();
    drop(receiver);
    assert_eq!(sender.budget.available_permits(), MAX_OUTBOUND_BYTES);
}

#[test]
fn queue_overflow_signals_disconnect_and_prevents_later_enqueues() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, mut receiver) = outbound_channel(1, 16, disconnect);
    sender.send(Message::Text("first".into())).unwrap();
    assert_eq!(
        sender.send(Message::Text("second".into())),
        Err(SendError::Full)
    );
    assert!(*disconnected.borrow());
    drop(receiver.try_recv().unwrap());
    assert_eq!(
        sender.send(Message::Text("third".into())),
        Err(SendError::Closed)
    );
    assert_eq!(sender.budget.available_permits(), 16);
}

#[test]
fn byte_overflow_signals_disconnect_without_consuming_budget() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, _receiver) = outbound_channel(64, 4, disconnect);
    assert_eq!(
        sender.send(Message::Text("large".into())),
        Err(SendError::Full)
    );
    assert!(*disconnected.borrow());
    assert_eq!(sender.budget.available_permits(), 4);
}

#[test]
fn closed_receiver_signals_disconnect_and_releases_failed_reservation() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = outbound_channel(1, 4, disconnect);
    drop(receiver);
    assert_eq!(
        sender.send(Message::Text("data".into())),
        Err(SendError::Closed)
    );
    assert!(*disconnected.borrow());
    assert_eq!(sender.budget.available_permits(), 4);
}

struct TestSink {
    messages: Arc<StdMutex<Vec<Message>>>,
    stall: bool,
    fail: bool,
    dropped: Arc<AtomicBool>,
}

impl Drop for TestSink {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl Sink<Message> for TestSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), io::Error> {
        self.messages.lock().unwrap().push(message);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        if self.stall {
            Poll::Pending
        } else if self.fail {
            Poll::Ready(Err(io::Error::other("test write failure")))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        self.poll_flush(cx)
    }
}

#[tokio::test(start_paused = true)]
async fn already_expired_outbound_frame_never_reaches_a_ready_sink() {
    let total = Arc::new(Semaphore::new(8));
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = outbound_channel(4, 8, disconnect.clone());
    let sender = sender.with_runtime_budget(total.clone());
    sender.send(Message::Text("obsolete".into())).unwrap();
    tokio::time::advance(Duration::from_secs(10)).await;
    let (tx, mut sent) = mpsc::unbounded_channel();
    let sink = futures_util::sink::unfold(tx, |tx, frame| async move {
        tx.send(frame).unwrap();
        Ok::<_, io::Error>(tx)
    });
    drop(sender);
    write_messages(
        Box::pin(sink),
        receiver,
        disconnect,
        Duration::from_secs(10),
    )
    .await;
    assert!(*disconnected.borrow());
    assert_eq!(total.available_permits(), 8);
    assert!(sent.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn outbound_deadline_includes_time_spent_behind_previous_frames() {
    let total = Arc::new(Semaphore::new(8));
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = outbound_channel(4, 8, disconnect.clone());
    let sender = sender.with_runtime_budget(total.clone());
    let local = sender.budget.clone();
    sender.send(Message::Text("aa".into())).unwrap();
    sender.send(Message::Text("bbbb".into())).unwrap();
    sender.send(Message::Text("cc".into())).unwrap();
    assert_eq!(total.available_permits(), 0);
    drop(sender);
    let (tx, mut completed) = mpsc::unbounded_channel();
    let sink = futures_util::sink::unfold(tx, |tx, frame| async move {
        tokio::time::sleep(Duration::from_secs(6)).await;
        tx.send(frame).unwrap();
        Ok::<_, io::Error>(tx)
    });
    let start = tokio::time::Instant::now();
    write_messages(
        Box::pin(sink),
        receiver,
        disconnect,
        Duration::from_secs(10),
    )
    .await;
    assert!(
        start.elapsed() <= Duration::from_secs(11),
        "backlog retained for {:?}",
        start.elapsed()
    );
    assert!(*disconnected.borrow());
    assert_eq!(completed.try_recv().unwrap(), Message::Text("aa".into()));
    assert!(completed.try_recv().is_err());
    assert_eq!(local.available_permits(), 8);
    assert_eq!(total.available_permits(), 8);
}

async fn failed_writer(stall: bool) {
    let (disconnect, mut disconnected) = watch::channel(false);
    let (sender, receiver) = outbound_channel(4, 12, disconnect.clone());
    sender.send(Message::Text("first".into())).unwrap();
    sender.send(Message::Text("second".into())).unwrap();
    let messages = Arc::new(StdMutex::new(Vec::new()));
    let dropped = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(write_messages(
        TestSink {
            messages: Arc::clone(&messages),
            stall,
            fail: !stall,
            dropped: Arc::clone(&dropped),
        },
        receiver,
        disconnect,
        Duration::from_millis(30),
    ));
    tokio::time::timeout(Duration::from_secs(1), disconnected.changed())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(*disconnected.borrow());
    assert_eq!(sender.budget.available_permits(), 12);
    assert_eq!(
        messages.lock().unwrap().len(),
        1,
        "writer stops after its first failure"
    );
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn stalled_write_expires_and_releases_all_queued_bytes() {
    failed_writer(true).await;
}

#[tokio::test]
async fn failed_write_disconnects_and_releases_all_queued_bytes() {
    failed_writer(false).await;
}

#[tokio::test]
async fn cancelling_stalled_writer_reclaims_in_flight_and_queued_byte_budget() {
    let (disconnect, _disconnected) = watch::channel(false);
    let (sender, receiver) = outbound_channel(4, 12, disconnect.clone());
    sender.send(Message::Text("first".into())).unwrap();
    sender.send(Message::Text("second".into())).unwrap();
    let messages = Arc::new(StdMutex::new(Vec::new()));
    let dropped = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(write_messages(
        TestSink {
            messages: Arc::clone(&messages),
            stall: true,
            fail: false,
            dropped: Arc::clone(&dropped),
        },
        receiver,
        disconnect,
        Duration::from_secs(60),
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        while messages.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        sender.budget.available_permits(),
        1,
        "in-flight write still owns its five-byte reservation"
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(sender.budget.available_permits(), 12);
    assert!(dropped.load(Ordering::SeqCst));
}

#[test]
fn cloned_senders_share_the_same_byte_budget() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, _receiver) = outbound_channel(4, 8, disconnect);
    let other_sender = sender.clone();
    sender.send(Message::Text("1234".into())).unwrap();
    other_sender.send(Message::Text("5678".into())).unwrap();
    assert_eq!(sender.send(Message::Text("9".into())), Err(SendError::Full));
    assert!(*disconnected.borrow());
    assert_eq!(
        other_sender.send(Message::Ping(Vec::new().into())),
        Err(SendError::Closed)
    );
}

#[tokio::test]
async fn healthy_writer_preserves_fifo_order_and_returns_byte_budget() {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = outbound_channel(4, 12, disconnect.clone());
    let budget = Arc::clone(&sender.budget);
    let expected = vec![
        Message::Text("first".into()),
        Message::Text("second".into()),
    ];
    for message in &expected {
        sender.send(message.clone()).unwrap();
    }
    drop(sender);
    let messages = Arc::new(StdMutex::new(Vec::new()));
    write_messages(
        TestSink {
            messages: Arc::clone(&messages),
            stall: false,
            fail: false,
            dropped: Arc::new(AtomicBool::new(false)),
        },
        receiver,
        disconnect,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(*messages.lock().unwrap(), expected);
    assert_eq!(budget.available_permits(), 12);
    assert!(!*disconnected.borrow());
}
