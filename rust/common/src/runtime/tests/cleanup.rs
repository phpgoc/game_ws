use super::*;
use crate::runtime::schedule_abandoned_room_cleanup;
use std::time::Duration;

const ROOM: &str = "cleanup-task-room";

#[path = "cleanup/ordering.rs"]
mod ordering;

#[path = "cleanup/failure.rs"]
mod failure;

#[path = "cleanup/deadline.rs"]
mod deadline;

#[path = "cleanup/disconnect_deadline.rs"]
mod disconnect_deadline;

#[path = "cleanup/churn.rs"]
mod churn;

fn join(service: &mut RoomService, session_id: SessionId, name: &str) {
    service.connect(session_id);
    let rejoin_token = service.rejoin_token_for_name(ROOM, name);
    let mut data = serde_json::json!({
        "name": name, "password": ROOM, "game_id": GameId::LANDLORD as i32,
    });
    if let Some(rejoin_token) = rejoin_token {
        data["rejoin_token"] = serde_json::Value::String(rejoin_token);
    }
    let dispatch = service
        .handle_common_request(
            session_id,
            &ClientRequest {
                route: share_type_public::Routes::JOIN as i32,
                data,
            },
            GameId::LANDLORD,
            || (GameSettings::new(1, 4), HashMap::new()),
        )
        .unwrap();
    assert!(!dispatch.messages.is_empty());
    assert_eq!(service.room_key_of(session_id).as_deref(), Some(ROOM));
}

fn service_with_owner() -> Arc<Mutex<RoomService>> {
    let mut service = RoomService::default();
    join(&mut service, 1, "owner");
    Arc::new(Mutex::new(service))
}

async fn assert_cancelled(task: tokio::task::JoinHandle<()>) {
    assert!(
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("obsolete cleanup must stop promptly")
            .expect_err("obsolete cleanup must be cancelled")
            .is_cancelled()
    );
}

#[tokio::test]
async fn owner_rejoin_cancels_cleanup_instead_of_leaving_a_sleeping_task() {
    let service = service_with_owner();
    let (_, token) = service.lock().await.disconnect_with_cleanup_grace(1);
    let task = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::new(Mutex::new(HashMap::new())),
        token.unwrap(),
        Duration::from_secs(60),
    )
    .await;

    join(&mut *service.lock().await, 2, "owner");
    assert_cancelled(task).await;
    assert!(service.lock().await.room_exists(ROOM));
    assert_eq!(
        Arc::strong_count(&service),
        1,
        "cancelled timer releases room service"
    );
}

#[tokio::test]
async fn repeated_disconnect_replaces_the_pending_cleanup_task() {
    let service = service_with_owner();
    join(&mut *service.lock().await, 2, "guest");
    let (_, token) = service.lock().await.disconnect_with_cleanup_grace(1);
    let task = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::new(Mutex::new(HashMap::new())),
        token.unwrap(),
        Duration::from_secs(60),
    )
    .await;

    let (_, next) = service.lock().await.disconnect_with_cleanup_grace(2);
    assert_cancelled(task).await;
    let replacement = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::new(Mutex::new(HashMap::new())),
        next.unwrap(),
        Duration::ZERO,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(1), replacement)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(service.lock().await.room_count(), 0);
}

#[tokio::test]
async fn removing_room_cancels_pending_cleanup_and_stale_registration() {
    let service = service_with_owner();
    let (_, token) = service.lock().await.disconnect_with_cleanup_grace(1);
    let token = token.unwrap();
    let task = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::new(Mutex::new(HashMap::new())),
        token.clone(),
        Duration::from_secs(60),
    )
    .await;
    assert!(service.lock().await.cleanup_abandoned_room(token.clone()));
    assert_cancelled(task).await;
    let stale = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::new(Mutex::new(HashMap::new())),
        token,
        Duration::from_secs(60),
    )
    .await;
    assert_cancelled(stale).await;
}

#[tokio::test]
async fn last_guest_quit_removes_room_and_cancels_owners_cleanup() {
    let service = service_with_owner();
    join(&mut *service.lock().await, 2, "guest");
    let (_, token) = service.lock().await.disconnect_with_cleanup_grace(1);
    let task = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::new(Mutex::new(HashMap::new())),
        token.unwrap(),
        Duration::from_secs(60),
    )
    .await;
    service
        .lock()
        .await
        .handle_common_request(
            2,
            &ClientRequest {
                route: share_type_public::Routes::QUIT as i32,
                data: serde_json::json!({}),
            },
            GameId::LANDLORD,
            || (GameSettings::new(1, 4), HashMap::new()),
        )
        .unwrap();

    assert_cancelled(task).await;
    assert_eq!(service.lock().await.room_count(), 0);
}

#[tokio::test]
async fn stale_timer_registration_does_not_cancel_the_new_disconnect_timer() {
    let service = service_with_owner();
    let (_, old) = service.lock().await.disconnect_with_cleanup_grace(1);
    join(&mut *service.lock().await, 2, "owner");
    let (_, new) = service.lock().await.disconnect_with_cleanup_grace(2);
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let current = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::clone(&senders),
        new.unwrap(),
        Duration::from_secs(60),
    )
    .await;
    let stale = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        senders,
        old.unwrap(),
        Duration::ZERO,
    )
    .await;
    assert_cancelled(stale).await;
    assert!(
        !current.is_finished(),
        "current disconnect keeps its grace period"
    );
    assert!(service.lock().await.room_exists(ROOM));
    join(&mut *service.lock().await, 3, "owner");
    assert_cancelled(current).await;
}

#[tokio::test]
async fn repeated_owner_reconnects_release_all_obsolete_timer_resources() {
    let service = service_with_owner();
    let senders = Arc::new(Mutex::new(HashMap::new()));
    for session in 1..=100 {
        let (_, token) = service.lock().await.disconnect_with_cleanup_grace(session);
        let task = schedule_abandoned_room_cleanup(
            Arc::clone(&service),
            Arc::clone(&senders),
            token.unwrap(),
            Duration::from_secs(60),
        )
        .await;
        join(&mut *service.lock().await, session + 1, "owner");
        assert_cancelled(task).await;
        assert_eq!(Arc::strong_count(&service), 1);
        assert_eq!(Arc::strong_count(&senders), 1);
    }
    assert_eq!(service.lock().await.room_count(), 1);
    assert_eq!(service.lock().await.session_position(101), Some(0));
}

#[tokio::test]
async fn expired_cleanup_delivers_disband_after_room_removal_even_when_sender_is_locked() {
    let service = service_with_owner();
    join(&mut *service.lock().await, 2, "guest");
    let stopped = Arc::new(tokio::sync::Notify::new());
    {
        let mut room = service.lock().await;
        let common = room.room_common_state(ROOM).unwrap();
        room.set_room_game_state(
            ROOM,
            Box::new(ordering::ObservedState {
                common,
                stopped: Arc::clone(&stopped),
            }),
        );
    }
    let (_, token) = service.lock().await.disconnect_with_cleanup_grace(1);
    let (sender, mut receiver, _) = session_sender_channel(8);
    let senders = Arc::new(Mutex::new(HashMap::from([(2, sender)])));
    let blocked_senders = senders.lock().await;
    let task = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::clone(&senders),
        token.unwrap(),
        Duration::ZERO,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(1), stopped.notified())
        .await
        .expect("expired cleanup stops the removed room");
    assert!(
        service.try_lock().is_err(),
        "cleanup keeps its mutation ordered"
    );
    drop(blocked_senders);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("disband event arrives promptly")
        .expect("guest receives disband event");
    let Message::Text(text) = frame else {
        panic!("expected text event");
    };
    let event: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
    assert!(!service.lock().await.room_exists(ROOM));
    assert_eq!(service.lock().await.room_key_of(2), None);
}
