use super::*;
use crate::{CommonGameState, GameState};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn failed_loop_rejects_full_or_closed_queues_without_skipping_healthy_recipients() {
    for closed in [false, true] {
        let service = Arc::new(Mutex::new(room()));
        {
            let mut room = service.lock().await;
            room.handle_common_request(
                4,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: serde_json::json!({
                        "name": "healthy-peer", "password": "broken",
                        "game_id": GameId::LANDLORD as i32,
                    }),
                },
                GameId::LANDLORD,
                || (GameSettings::new(1, 3), HashMap::new()),
            )
            .unwrap();
            assert_eq!(room.session_position(4), Some(2));
        }
        let (slow, mut slow_messages, disconnected) = session_sender_channel(1);
        if closed {
            slow_messages.close();
        } else {
            slow.send(Message::Text("already full".into())).unwrap();
        }
        // 让第一个待通知成员就是坏队列，避免依赖 HashMap 恰好先遍历健康成员。
        let recipients = service.lock().await.connected_session_ids("broken");
        assert_eq!(recipients.len(), 3);
        let slow_session = recipients[0];
        let (other, mut other_messages, other_disconnected) = session_sender_channel(8);
        let mut senders = HashMap::from([(slow_session, slow), (3, other)]);
        let mut healthy_channels = Vec::new();
        for &session in &recipients[1..] {
            let (sender, messages, disconnected) = session_sender_channel(8);
            senders.insert(session, sender);
            healthy_channels.push((session, messages, disconnected));
        }
        let senders = Arc::new(Mutex::new(senders));
        let healthy_common = service.lock().await.room_common_state("healthy").unwrap();
        let (finished, finalizer) = tokio::sync::oneshot::channel();
        {
            let mut room = service.lock().await;
            room.rooms.get_mut("broken").unwrap().official_match =
                crate::OfficialMatchHandle::spawn(
                    &tokio::runtime::Handle::current(),
                    room.official_tasks.clone(),
                    async { Ok(Some((101, HashMap::new()))) },
                    move |id| async move {
                        finished.send(id).unwrap();
                    },
                );
            assert!(room.game_loop_guard("broken").unwrap().spawn(
                service.clone(),
                senders,
                async { panic!("injected loop failure with an unavailable recipient") },
            ));
        }
        for (session, messages, disconnected) in &mut healthy_channels {
            let Message::Text(text) = tokio::time::timeout(Duration::from_secs(2), messages.recv())
                .await
                .expect("bad first recipient cannot block the next healthy recipient")
                .unwrap()
            else {
                panic!("healthy peer {session} receives a text event");
            };
            let event: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["code"], WsCode::DISBAND as i32);
            assert!(messages.try_recv().is_err(), "only one DISBAND");
            assert!(!*disconnected.borrow());
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), finalizer)
                .await
                .expect("retirement must finish the match before runtime shutdown")
                .unwrap(),
            101,
        );
        assert!(!healthy_common.lock().unwrap().stop_requested);
        let (tasks, failures) = service.lock().await.close_runtime_tasks();
        assert!(failures.is_empty());
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                crate::official::drain_official_tasks(tasks),
            )
            .await
            .expect("a full or closed client queue cannot block loop retirement"),
            1,
        );
        assert!(!*other_disconnected.borrow());
        assert!(other_messages.try_recv().is_err(), "no cross-room event");
        if !closed {
            assert!(*disconnected.borrow(), "the full queue requests disconnect");
            assert_eq!(
                slow_messages.try_recv().unwrap(),
                Message::Text("already full".into()),
            );
        }
        assert!(slow_messages.try_recv().is_err());
        let room = service
            .try_lock()
            .expect("retirement releases the room lock");
        assert!(!room.room_exists("broken"));
        assert!(room.room_exists("healthy"));
        for session in [1, 2, 4] {
            assert_eq!(room.room_key_of(session), None);
        }
        assert_eq!(room.room_key_of(3).as_deref(), Some("healthy"));
    }
}

struct ObservedStop {
    common: Arc<std::sync::Mutex<CommonGameState>>,
    stopped: Arc<Notify>,
}

impl GameState for ObservedStop {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<CommonGameState>> {
        self.common.clone()
    }

    fn request_stop(&mut self) {
        self.common.lock().unwrap().request_stop();
        self.stopped.notify_one();
    }
}

#[tokio::test]
async fn failed_loop_holds_room_until_disband_is_queued_before_recreated_join() {
    let service = Arc::new(Mutex::new(room()));
    let stopped = Arc::new(Notify::new());
    let (sender, mut messages, disconnected) = session_sender_channel(8);
    let senders = Arc::new(Mutex::new(HashMap::from([(2, sender)])));
    let blocked = senders.lock().await;
    let old_identity = {
        let mut room = service.lock().await;
        let common = room.room_common_state("broken").unwrap();
        room.set_room_game_state(
            "broken",
            Box::new(ObservedStop {
                common,
                stopped: stopped.clone(),
            }),
        );
        let identity = room.room_identity("broken").unwrap();
        assert!(room.game_loop_guard("broken").unwrap().spawn(
            service.clone(),
            senders.clone(),
            async { panic!("injected failure while retirement delivery waits") },
        ));
        identity
    };
    tokio::time::timeout(Duration::from_secs(2), stopped.notified())
        .await
        .expect("supervisor reaches retirement before sender lock is released");
    assert!(
        service.try_lock().is_err(),
        "new JOIN must wait for the old DISBAND to be queued",
    );
    assert!(messages.try_recv().is_err());
    drop(blocked);
    let (tasks, failures) = {
        let mut room = service.lock().await;
        assert!(!room.room_exists("broken"));
        let joined = room
            .handle_common_request(
                2,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: serde_json::json!({
                        "name": "replacement", "password": "broken",
                        "game_id": GameId::LANDLORD as i32,
                    }),
                },
                GameId::LANDLORD,
                || (GameSettings::new(1, 3), HashMap::new()),
            )
            .unwrap();
        assert_ne!(room.room_identity("broken"), Some(old_identity));
        let senders = senders.lock().await;
        for delivery in joined.messages {
            if let Some(sender) = senders.get(&delivery.recipient) {
                sender
                    .send(crate::to_text_message(&delivery.payload).unwrap())
                    .unwrap();
            }
        }
        assert_eq!(room.session_position(2), Some(0));
        assert!(room.room_exists("healthy"));
        room.close_runtime_tasks()
    };
    assert!(failures.is_empty());
    assert_eq!(crate::official::drain_official_tasks(tasks).await, 1);
    for (index, code) in [
        WsCode::DISBAND as i32,
        share_type_public::WsResponseCode::JOINED as i32,
    ]
    .into_iter()
    .enumerate()
    {
        let Message::Text(text) = messages.try_recv().unwrap() else {
            panic!("text event or response");
        };
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["code"], code);
        if index == 0 {
            assert!(value.get("route").is_none());
        } else {
            assert_eq!(value["route"], Routes::JOIN as i32);
        }
    }
    assert!(messages.try_recv().is_err());
    assert!(!*disconnected.borrow());
}
