use super::*;
use serde::{Serialize, Serializer, ser::SerializeSeq};

struct InspectPrefix<F>(F);

impl<F: Fn()> Serialize for InspectPrefix<F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(1))?;
        sequence.serialize_element("你好")?;
        (self.0)();
        sequence.end()
    }
}

#[test]
fn encoding_holds_shared_bytes_before_the_message_is_queued() {
    let total = Arc::new(Semaphore::new(12));
    let (disconnect, first_disconnected) = watch::channel(false);
    let (first, mut first_rx) = message_channel_with_budget(1, 16, disconnect, Arc::clone(&total));
    let (disconnect, second_disconnected) = watch::channel(false);
    let (second, second_rx) = message_channel_with_budget(1, 8, disconnect, Arc::clone(&total));

    first
        .send_serialized(&InspectPrefix(|| {
            assert!(first_rx.is_empty());
            assert_eq!(
                total.available_permits(),
                3,
                "UTF-8 JSON prefix is already charged"
            );
            assert_eq!(
                second.send(Message::Text("1234".into())),
                Err(SessionSendError::Full)
            );
        }))
        .unwrap();

    let message = first_rx.try_recv().unwrap();
    assert_eq!(message.message, Message::Text("[\"你好\"]".into()));
    assert_eq!(total.available_permits(), 2);
    assert!(!*first_disconnected.borrow());
    assert!(*second_disconnected.borrow());
    drop((message, second_rx));
    assert_eq!(first.budget.available_permits(), 16);
    assert_eq!(total.available_permits(), 12);
}

#[test]
fn escaped_json_overflow_returns_partial_encoding_and_queue_reservations() {
    for (connection_bytes, total_bytes) in [(32, 64), (64, 32)] {
        let total = Arc::new(Semaphore::new(total_bytes));
        let (disconnect, disconnected) = watch::channel(false);
        let (sender, mut receiver) =
            message_channel_with_budget(1, connection_bytes, disconnect, Arc::clone(&total));
        // 原值只有十字节，JSON 转义后超过连接预算，不能按原字符串长度放行。
        assert!(matches!(
            sender.send_serialized(&"\0".repeat(10)),
            Err(SendSerializedError::Queue(SessionSendError::Full))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(*disconnected.borrow());
        assert_eq!(sender.budget.available_permits(), connection_bytes);
        assert_eq!(total.available_permits(), total_bytes);

        let (disconnect, _) = watch::channel(false);
        let (healthy, healthy_rx) =
            message_channel_with_budget(1, total_bytes, disconnect, Arc::clone(&total));
        healthy
            .send(Message::Text("x".repeat(total_bytes).into()))
            .unwrap();
        assert_eq!(total.available_permits(), 0);
        drop(healthy_rx);
        assert_eq!(total.available_permits(), total_bytes);
    }
}

struct MustNotSerialize;

#[test]
fn receiver_dropped_during_encoding_rejects_the_message_and_returns_all_bytes() {
    let total = Arc::new(Semaphore::new(32));
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, receiver) = message_channel_with_budget(1, 16, disconnect, Arc::clone(&total));
    let receiver = std::cell::RefCell::new(Some(receiver));
    assert!(matches!(
        sender.send_serialized(&InspectPrefix(|| drop(receiver.borrow_mut().take()))),
        Err(SendSerializedError::Queue(SessionSendError::Closed))
    ));
    assert!(*disconnected.borrow());
    assert_eq!(sender.budget.available_permits(), 16);
    assert_eq!(total.available_permits(), 32);
}

impl Serialize for MustNotSerialize {
    fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        panic!("full or closed queue must reject before JSON encoding")
    }
}

#[test]
fn full_and_closed_queues_skip_encoding_without_leaking_bytes() {
    for closed in [false, true] {
        let (disconnect, disconnected) = watch::channel(false);
        let (sender, receiver) = message_channel(1, 32, disconnect);
        let expected = if closed {
            drop(receiver);
            SessionSendError::Closed
        } else {
            sender.send(Message::Ping(Vec::new().into())).unwrap();
            SessionSendError::Full
        };
        assert!(matches!(sender.send_serialized(&MustNotSerialize),
            Err(SendSerializedError::Queue(error)) if error == expected));
        assert_eq!(sender.budget.available_permits(), 32);
        assert!(*disconnected.borrow());
    }
}

struct FailingPayload;

impl Serialize for FailingPayload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(2))?;
        sequence.serialize_element("partial")?;
        Err(serde::ser::Error::custom("intentional JSON failure"))
    }
}

#[test]
fn serialization_failure_releases_partial_bytes_and_the_reserved_queue_slot() {
    let total = Arc::new(Semaphore::new(64));
    let (disconnect, disconnected) = watch::channel(false);
    let (sender, mut receiver) = message_channel_with_budget(1, 32, disconnect, Arc::clone(&total));
    assert!(matches!(
        sender.send_serialized(&FailingPayload),
        Err(SendSerializedError::Json(_))
    ));
    assert_eq!(sender.budget.available_permits(), 32);
    assert_eq!(total.available_permits(), 64);
    assert!(!*disconnected.borrow());
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    sender.send_serialized(&"ok").unwrap();
    let message = receiver.try_recv().unwrap();
    assert_eq!(message.message, Message::Text("\"ok\"".into()));
    assert_eq!(total.available_permits(), 60);
    drop(message);
    assert_eq!(total.available_permits(), 64);
}
