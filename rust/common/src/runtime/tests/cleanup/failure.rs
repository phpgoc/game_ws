use super::*;
use crate::{CommonGameState, GameState};

struct BrokenStop {
    common: Arc<std::sync::Mutex<CommonGameState>>,
    broken_common: bool,
}

impl GameState for BrokenStop {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<CommonGameState>> {
        assert!(!self.broken_common, "common state getter failed");
        self.common.clone()
    }
    fn request_stop(&mut self) {
        panic!("scheduled stop failed");
    }
}

#[tokio::test]
async fn scheduled_cleanup_failure_still_sends_disband_and_finishes_late_official_creation() {
    assert_scheduled_failure(false).await;
}

#[tokio::test]
async fn scheduled_cleanup_with_broken_common_callback_still_unbinds_live_sessions() {
    assert_scheduled_failure(true).await;
}

async fn assert_scheduled_failure(broken_common: bool) {
    let service = Arc::new(Mutex::new(RoomService::default()));
    let (create, creation) = tokio::sync::oneshot::channel();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let (token, common) = {
        let mut room = service.lock().await;
        for (session_id, name) in [(1, "owner"), (2, "guest")] {
            room.handle_common_request(
                session_id,
                &ClientRequest {
                    route: share_type_public::Routes::JOIN as i32,
                    data: serde_json::json!({
                        "name": name, "password": ROOM, "game_id": GameId::LANDLORD as i32,
                        "session_id": format!("fixture-{session_id}"),
                    }),
                },
                GameId::LANDLORD,
                || (GameSettings::new(1, 4), HashMap::new()),
            )
            .unwrap();
        }
        room.spawn_room_official_match(
            ROOM,
            |_, _| async move {
                creation.await.unwrap();
                Some((101, HashMap::new()))
            },
            move |id| async move {
                finish.send(id).unwrap();
            },
        );
        assert!(room.room_official_match(ROOM).is_some());
        let common = room.room_common_state(ROOM).unwrap();
        let token = room.disconnect_with_cleanup_grace(1).1.unwrap();
        room.set_room_game_state(
            ROOM,
            Box::new(BrokenStop {
                common: common.clone(),
                broken_common,
            }),
        );
        (token, common)
    };
    let (sender, mut receiver, _) = session_sender_channel(8);
    let senders = Arc::new(Mutex::new(HashMap::from([(2, sender)])));
    let task =
        schedule_abandoned_room_cleanup(service.clone(), senders, token.clone(), Duration::ZERO)
            .await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .expect("cleanup task must not panic");
    let Message::Text(text) = receiver.try_recv().expect("guest receives DISBAND") else {
        panic!("text event")
    };
    let event: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
    assert_eq!(common.lock().unwrap().stop_requested, !broken_common);
    {
        let mut room = service.lock().await;
        assert!(!room.room_exists(ROOM));
        assert_eq!(room.room_key_of(2), None);
        join(&mut room, 2, "guest");
        assert!(room.complete_scheduled_cleanup(token).is_none());
        assert_eq!(room.session_position(2), Some(0));
    }
    create.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), finished)
            .await
            .unwrap()
            .unwrap(),
        101
    );
    let (tasks, failures) = service.lock().await.close_runtime_tasks();
    assert!(failures.is_empty());
    crate::official::drain_official_tasks(tasks).await;
}
