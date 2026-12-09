use std::{collections::HashMap, sync::Arc};

use serde_json::json;
use tokio::sync::{Mutex, Semaphore, watch};

use super::*;
use crate::runtime::{SessionQueue, message_queue};
use crate::{Delivery, SessionId};

fn event(recipient: SessionId, data: serde_json::Value) -> Delivery {
    Delivery {
        recipient,
        payload: OutboundPayload::Event(share_type_public::CommonEvent { code: 99, data }),
    }
}

#[tokio::test]
async fn oversized_recipient_does_not_block_other_recipients_or_change_wire_order() {
    let total = Arc::new(Semaphore::new(512));
    let (disconnect, failed) = watch::channel(false);
    let (queue, mut failed_rx) =
        message_queue::message_channel_with_budget(4, 128, disconnect.clone(), total.clone());
    let blocked = SessionSender {
        tx: SessionQueue::Budgeted(queue),
        disconnect,
    };
    let (disconnect, healthy) = watch::channel(false);
    let (queue, mut healthy_rx) =
        message_queue::message_channel_with_budget(4, 512, disconnect.clone(), total.clone());
    let available = SessionSender {
        tx: SessionQueue::Budgeted(queue),
        disconnect,
    };
    let senders = Arc::new(Mutex::new(HashMap::from([(1, blocked), (2, available)])));
    let first = event(2, json!({"index": 1, "text": "你好\n\""}));
    let second = event(2, json!({"index": 2, "text": "ready"}));
    let expected = [
        to_text_message(&first.payload).unwrap(),
        to_text_message(&second.payload).unwrap(),
    ];

    deliver_dispatch(
        Dispatch {
            messages: vec![
                event(1, json!("x".repeat(1024))),
                first,
                event(1, json!("must be skipped after disconnect")),
                event(999, json!("unknown session")),
                second,
            ],
        },
        &senders,
    )
    .await
    .unwrap();

    assert!(*failed.borrow());
    assert!(!*healthy.borrow());
    assert!(failed_rx.try_recv().is_err());
    for expected in expected {
        let writing = healthy_rx.try_recv().unwrap();
        assert_eq!(writing.message, expected);
    }
    assert!(healthy_rx.try_recv().is_err());
    assert_eq!(total.available_permits(), 512);
}
