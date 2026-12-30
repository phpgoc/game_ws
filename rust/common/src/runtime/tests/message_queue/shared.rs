use super::*;

#[test]
fn separate_runtimes_do_not_share_their_outbound_budget() {
    let first = crate::runtime::GameRegistry::new();
    let second = crate::runtime::GameRegistry::new();
    assert_eq!(first.outbound_budget.available_permits(), 64 * 1024 * 1024);
    let reserved = first.outbound_budget.clone().try_acquire_owned().unwrap();
    assert_eq!(second.outbound_budget.available_permits(), 64 * 1024 * 1024);
    assert!(!Arc::ptr_eq(&first.outbound_budget, &first.inbound_budget));
    drop(reserved);
    assert_eq!(first.outbound_budget.available_permits(), 64 * 1024 * 1024);
}

fn channel(
    total: &Arc<Semaphore>,
    capacity: usize,
) -> (Sender, mpsc::Receiver<QueuedMessage>, watch::Receiver<bool>) {
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) =
        message_channel_with_budget(capacity, 8, disconnect, Arc::clone(total));
    (sender, receiver, disconnected)
}

#[tokio::test(start_paused = true)]
async fn already_expired_outbound_frame_never_reaches_a_ready_sink() {
    let total = Arc::new(Semaphore::new(8));
    let (sender, receiver, disconnected) = channel(&total, 4);
    let disconnect = sender.disconnect.clone();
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
    let (sender, receiver, disconnected) = channel(&total, 4);
    let disconnect = sender.disconnect.clone();
    let local = sender.budget.clone();
    sender.send(Message::Text("aa".into())).unwrap();
    sender.send_serialized(&"bb").unwrap();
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

#[tokio::test]
async fn connections_share_total_bytes_even_after_messages_leave_the_queue() {
    let total = Arc::new(Semaphore::new(12));
    let (first, mut first_rx, first_disconnected) = channel(&total, 4);
    let (second, second_rx, second_disconnected) = channel(&total, 4);
    first.send(Message::Text("12345678".into())).unwrap();
    let writing = first_rx.recv().await.unwrap();
    second.send(Message::Text("1234".into())).unwrap();
    assert_eq!(total.available_permits(), 0);
    assert_eq!(
        second.send(Message::Text("x".into())),
        Err(SessionSendError::Full)
    );
    assert_eq!(second.budget.available_permits(), 4);
    assert!(*second_disconnected.borrow());
    assert!(!*first_disconnected.borrow());
    drop(second_rx);
    assert_eq!(total.available_permits(), 4);
    drop(writing);
    assert_eq!(total.available_permits(), 12);
    first.send(Message::Text("healthy".into())).unwrap();
    assert_eq!(
        second.send(Message::Ping(Vec::new().into())),
        Err(SessionSendError::Closed)
    );
    drop(first_rx);
    assert_eq!(total.available_permits(), 12);
}

#[test]
fn queue_full_returns_both_reservations_without_disconnecting_other_connections() {
    let total = Arc::new(Semaphore::new(12));
    let (first, first_rx, _) = channel(&total, 1);
    let (second, second_rx, second_disconnected) = channel(&total, 4);
    first.send(Message::Text("1234".into())).unwrap();
    assert_eq!(
        first.send(Message::Text("5678".into())),
        Err(SessionSendError::Full)
    );
    assert_eq!(first.budget.available_permits(), 4);
    assert_eq!(total.available_permits(), 8);
    second.send(Message::Text("12345678".into())).unwrap();
    assert!(!*second_disconnected.borrow());
    drop((first_rx, second_rx));
    assert_eq!(total.available_permits(), 12);
}

#[test]
fn oversized_and_closed_queue_rejections_never_leak_global_bytes() {
    for closed in [false, true] {
        let total = Arc::new(Semaphore::new(16));
        let (sender, receiver, disconnected) = channel(&total, 4);
        if closed {
            drop(receiver);
            assert_eq!(
                sender.send(Message::Text("1234".into())),
                Err(SessionSendError::Closed)
            );
        } else {
            assert_eq!(
                sender.send(Message::Text("123456789".into())),
                Err(SessionSendError::Full)
            );
        }
        assert!(*disconnected.borrow());
        assert_eq!(sender.budget.available_permits(), 8);
        assert_eq!(total.available_permits(), 16);
    }
}

#[tokio::test]
async fn successful_failed_and_timed_out_writes_return_global_bytes() {
    for (stall, fail) in [(false, false), (false, true), (true, false)] {
        let total = Arc::new(Semaphore::new(8));
        let (sender, receiver, disconnected) = channel(&total, 4);
        sender.send(Message::Text("1234".into())).unwrap();
        sender.send(Message::Text("5678".into())).unwrap();
        let written = Arc::new(AtomicUsize::new(0));
        let disconnect = sender.disconnect.clone();
        drop(sender);
        tokio::time::timeout(
            Duration::from_secs(1),
            write_messages(
                TestSink {
                    stall,
                    fail,
                    written: written.clone(),
                },
                receiver,
                disconnect,
                Duration::from_millis(25),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            written.load(Ordering::SeqCst),
            if stall || fail { 1 } else { 2 }
        );
        assert_eq!(*disconnected.borrow(), stall || fail);
        assert_eq!(total.available_permits(), 8);
    }
}

#[tokio::test]
async fn aborting_active_writer_returns_global_bytes_for_other_connections() {
    let total = Arc::new(Semaphore::new(8));
    let (sender, receiver, _) = channel(&total, 4);
    sender.send(Message::Text("1234".into())).unwrap();
    sender.send(Message::Text("5678".into())).unwrap();
    let written = Arc::new(AtomicUsize::new(0));
    let writer = tokio::spawn(write_messages(
        TestSink {
            stall: true,
            fail: false,
            written: written.clone(),
        },
        receiver,
        sender.disconnect.clone(),
        Duration::from_secs(60),
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        while written.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(total.available_permits(), 0);
    writer.abort();
    assert!(writer.await.unwrap_err().is_cancelled());
    assert_eq!(total.available_permits(), 8);
    let (healthy, healthy_rx, disconnected) = channel(&total, 4);
    healthy.send(Message::Text("12345678".into())).unwrap();
    assert!(!*disconnected.borrow());
    drop(healthy_rx);
    assert_eq!(total.available_permits(), 8);
}
