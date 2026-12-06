use super::*;

const GRACE: Duration = Duration::from_secs(30);

async fn assert_expired(
    service: &Arc<Mutex<RoomService>>,
    receiver: &mut mpsc::Receiver<Message>,
    common: &Arc<std::sync::Mutex<crate::CommonGameState>>,
    mut task: tokio::task::JoinHandle<()>,
) {
    let completed = tokio::time::timeout(Duration::from_millis(1), &mut task).await;
    if completed.is_err() {
        task.abort();
        let _ = task.await;
    }
    completed
        .expect("guest disconnect must not restart the owner's cleanup grace")
        .expect("cleanup succeeds");
    let room = service.lock().await;
    assert!(!room.room_exists(ROOM));
    for session in [2, 3, 10, 11, 12] {
        assert_eq!(room.room_key_of(session), None);
    }
    let state = common.lock().unwrap();
    assert!(state.stop_requested);
    assert_eq!(state.turn_countdown, 0);
    let Message::Text(text) = receiver.try_recv().expect("observer receives DISBAND") else {
        panic!("text event");
    };
    let event: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
    assert!(receiver.try_recv().is_err(), "only one DISBAND is queued");
}

async fn fixture() -> (
    Arc<Mutex<RoomService>>,
    crate::SessionSenders,
    mpsc::Receiver<Message>,
    crate::room::RoomCleanupToken,
    Arc<std::sync::Mutex<crate::CommonGameState>>,
) {
    let service = service_with_owner();
    let (common, token) = {
        let mut room = service.lock().await;
        join(&mut room, 2, "guest");
        join(&mut room, 3, "observer");
        let common = room.room_common_state(ROOM).unwrap();
        common.lock().unwrap().turn_countdown = 17;
        let token = room.disconnect_with_cleanup_grace(1).1.unwrap();
        (common, token)
    };
    let (sender, receiver, _) = session_sender_channel(8);
    let senders = Arc::new(Mutex::new(HashMap::from([(3, sender)])));
    (service, senders, receiver, token, common)
}

#[tokio::test(start_paused = true)]
async fn guest_disconnect_replaces_timer_without_extending_owner_grace() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let first =
        schedule_abandoned_room_cleanup(service.clone(), senders.clone(), token, GRACE).await;
    tokio::time::advance(Duration::from_secs(20)).await;
    let token = service
        .lock()
        .await
        .disconnect_with_cleanup_grace(2)
        .1
        .unwrap();
    assert_cancelled(first).await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(service.lock().await.room_exists(ROOM));
    assert!(receiver.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn guest_churn_cannot_keep_an_abandoned_owner_room_alive() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let mut task =
        schedule_abandoned_room_cleanup(service.clone(), senders.clone(), token, GRACE).await;
    let mut guest_session = 2;
    for rejoined_session in 10..13 {
        tokio::time::advance(Duration::from_secs(8)).await;
        let token = service
            .lock()
            .await
            .disconnect_with_cleanup_grace(guest_session)
            .1
            .unwrap();
        assert_cancelled(task).await;
        task =
            schedule_abandoned_room_cleanup(service.clone(), senders.clone(), token, GRACE).await;
        join(&mut *service.lock().await, rejoined_session, "guest");
        guest_session = rejoined_session;
    }
    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(service.lock().await.room_exists(ROOM));
    assert!(receiver.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn guest_disconnect_after_owner_deadline_cannot_restart_unscheduled_cleanup() {
    let (service, senders, mut receiver, old, common) = fixture().await;
    tokio::time::advance(GRACE + Duration::from_secs(1)).await;
    let token = service
        .lock()
        .await
        .disconnect_with_cleanup_grace(2)
        .1
        .unwrap();
    let stale = schedule_abandoned_room_cleanup(service.clone(), senders.clone(), old, GRACE).await;
    assert_cancelled(stale).await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn owner_reconnect_starts_a_fresh_grace_that_later_guests_cannot_extend() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let first =
        schedule_abandoned_room_cleanup(service.clone(), senders.clone(), token, GRACE).await;
    tokio::time::advance(Duration::from_secs(20)).await;
    join(&mut *service.lock().await, 4, "owner");
    assert_cancelled(first).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    let token = service
        .lock()
        .await
        .disconnect_with_cleanup_grace(4)
        .1
        .unwrap();
    let second =
        schedule_abandoned_room_cleanup(service.clone(), senders.clone(), token, GRACE).await;
    tokio::time::advance(Duration::from_secs(20)).await;
    assert!(service.lock().await.room_exists(ROOM));
    assert!(!common.lock().unwrap().stop_requested);
    let token = service
        .lock()
        .await
        .disconnect_with_cleanup_grace(2)
        .1
        .unwrap();
    assert_cancelled(second).await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(service.lock().await.room_exists(ROOM));
    assert!(receiver.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn last_guest_disconnect_keeps_owner_deadline_even_when_no_human_remains() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let first =
        schedule_abandoned_room_cleanup(service.clone(), senders.clone(), token, GRACE).await;
    tokio::time::advance(Duration::from_secs(20)).await;
    let second_token = service
        .lock()
        .await
        .disconnect_with_cleanup_grace(2)
        .1
        .unwrap();
    assert_cancelled(first).await;
    let second =
        schedule_abandoned_room_cleanup(service.clone(), senders.clone(), second_token, GRACE)
            .await;
    tokio::time::advance(Duration::from_secs(9)).await;
    let last_token = service
        .lock()
        .await
        .disconnect_with_cleanup_grace(3)
        .1
        .unwrap();
    assert_cancelled(second).await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, last_token, GRACE).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::timeout(Duration::from_millis(1), task)
        .await
        .expect("last human departure must not extend the owner deadline")
        .unwrap();
    assert!(!service.lock().await.room_exists(ROOM));
    let state = common.lock().unwrap();
    assert!(state.stop_requested);
    assert_eq!(state.turn_countdown, 0);
    assert!(
        receiver.try_recv().is_err(),
        "no disconnected observer receives DISBAND"
    );
}

#[tokio::test(start_paused = true)]
async fn recreated_room_does_not_inherit_a_previous_owners_disconnect_origin() {
    let (service, senders, mut receiver, old, _) = fixture().await;
    let identity = service.lock().await.room_identity(ROOM).unwrap();
    service
        .lock()
        .await
        .retire_failed_background_game(ROOM, &identity)
        .unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    let (common, token) = {
        let mut room = service.lock().await;
        join(&mut room, 4, "owner");
        join(&mut room, 2, "guest");
        join(&mut room, 3, "observer");
        let common = room.room_common_state(ROOM).unwrap();
        common.lock().unwrap().turn_countdown = 17;
        let token = room.disconnect_with_cleanup_grace(4).1.unwrap();
        (common, token)
    };
    let stale = schedule_abandoned_room_cleanup(service.clone(), senders.clone(), old, GRACE).await;
    assert_cancelled(stale).await;
    let first =
        schedule_abandoned_room_cleanup(service.clone(), senders.clone(), token, GRACE).await;
    tokio::time::advance(Duration::from_secs(20)).await;
    assert!(service.lock().await.room_exists(ROOM));
    let token = service
        .lock()
        .await
        .disconnect_with_cleanup_grace(2)
        .1
        .unwrap();
    assert_cancelled(first).await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(service.lock().await.room_exists(ROOM));
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}
