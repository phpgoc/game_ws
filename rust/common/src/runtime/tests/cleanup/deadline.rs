use super::*;
use crate::SessionSenders;

const GRACE: Duration = share_type_public::r#const::ROOM_RECONNECT_GRACE;

async fn fixture() -> (
    Arc<Mutex<RoomService>>,
    SessionSenders,
    mpsc::Receiver<Message>,
    crate::room::RoomCleanupToken,
    Arc<std::sync::Mutex<crate::CommonGameState>>,
) {
    let service = service_with_owner();
    let token;
    let common;
    {
        let mut room = service.lock().await;
        join(&mut room, 2, "guest");
        common = room.room_common_state(ROOM).unwrap();
        common.lock().unwrap().turn_countdown = 17;
        token = room.disconnect_with_cleanup_grace(1).1.unwrap();
    }
    let (sender, receiver, _) = session_sender_channel(8);
    let senders = Arc::new(Mutex::new(HashMap::from([(2, sender)])));
    (service, senders, receiver, token, common)
}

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
        .expect("expired grace must not restart after lock contention or a delayed first poll")
        .expect("cleanup succeeds");
    let room = service.lock().await;
    assert!(!room.room_exists(ROOM));
    assert_eq!(room.room_key_of(2), None);
    let state = common.lock().unwrap();
    assert!(state.stop_requested);
    assert_eq!(state.turn_countdown, 0);
    let Message::Text(text) = receiver.try_recv().expect("guest receives DISBAND") else {
        panic!("text event");
    };
    let event: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
    assert!(receiver.try_recv().is_err(), "only one DISBAND is queued");
}

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_includes_time_waiting_to_register_the_task() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let locked = service.lock().await;
    let registration = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE);
    tokio::pin!(registration);
    assert!(futures_util::poll!(&mut registration).is_pending());
    tokio::time::advance(GRACE + Duration::from_secs(1)).await;
    assert!(!common.lock().unwrap().stop_requested);
    drop(locked);
    let task = registration.await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_includes_time_before_the_spawned_task_is_first_polled() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    // 当前线程尚未让出，后台任务第一次轮询时宽限期已经过去。
    tokio::time::advance(GRACE + Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_preserves_only_the_remaining_grace_after_registration() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let locked = service.lock().await;
    let registration = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE);
    tokio::pin!(registration);
    assert!(futures_util::poll!(&mut registration).is_pending());
    tokio::time::advance(Duration::from_secs(20)).await;
    drop(locked);
    let task = registration.await;
    tokio::time::advance(GRACE - Duration::from_secs(21)).await;
    assert!(!task.is_finished());
    assert!(service.lock().await.room_exists(ROOM));
    assert_eq!(common.lock().unwrap().turn_countdown, 17);
    assert!(receiver.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_keeps_the_full_grace_without_contention() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    assert_eq!(GRACE, Duration::from_secs(120));
    tokio::time::advance(Duration::from_secs(119)).await;
    assert!(!task.is_finished());
    assert!(service.lock().await.room_exists(ROOM));
    assert_eq!(common.lock().unwrap().turn_countdown, 17);
    assert!(receiver.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_does_not_restart_while_expired_task_waits_for_the_room() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    tokio::task::yield_now().await;
    let locked = service.lock().await;
    tokio::time::advance(GRACE + Duration::from_secs(20)).await;
    assert!(!common.lock().unwrap().stop_requested);
    assert!(receiver.try_recv().is_err());
    drop(locked);
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn delayed_cleanup_registration_cannot_retire_a_reconnected_owner() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let mut locked = service.lock().await;
    let identity = locked.room_identity(ROOM).unwrap();
    let registration = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE);
    tokio::pin!(registration);
    assert!(futures_util::poll!(&mut registration).is_pending());
    tokio::time::advance(GRACE + Duration::from_secs(1)).await;
    join(&mut locked, 3, "owner");
    drop(locked);
    assert_cancelled(registration.await).await;
    let room = service.lock().await;
    assert_eq!(room.room_identity(ROOM), Some(identity));
    assert_eq!(room.session_position(3), Some(0));
    assert_eq!(room.room_key_of(2).as_deref(), Some(ROOM));
    let state = common.lock().unwrap();
    assert!(!state.stop_requested);
    assert!(!state.is_disconnected(0));
    assert_eq!(state.turn_countdown, 17);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn delayed_cleanup_registration_cannot_retire_a_rebuilt_room() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    let mut locked = service.lock().await;
    let identity = locked.room_identity(ROOM).unwrap();
    let registration =
        schedule_abandoned_room_cleanup(service.clone(), senders, token.clone(), GRACE);
    tokio::pin!(registration);
    assert!(futures_util::poll!(&mut registration).is_pending());
    tokio::time::advance(GRACE + Duration::from_secs(1)).await;
    assert!(locked.cleanup_abandoned_room(token));
    join(&mut locked, 3, "new-owner");
    let current = locked.room_common_state(ROOM).unwrap();
    current.lock().unwrap().turn_countdown = 23;
    assert_ne!(locked.room_identity(ROOM), Some(identity));
    drop(locked);
    assert_cancelled(registration.await).await;
    let room = service.lock().await;
    assert_eq!(room.session_position(3), Some(0));
    assert!(Arc::ptr_eq(
        &room.room_common_state(ROOM).unwrap(),
        &current
    ));
    assert!(common.lock().unwrap().stop_requested);
    let state = current.lock().unwrap();
    assert!(!state.stop_requested);
    assert_eq!(state.turn_countdown, 23);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_includes_delay_between_disconnect_and_scheduling() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    tokio::time::advance(Duration::from_secs(20)).await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    tokio::time::advance(GRACE - Duration::from_secs(21)).await;
    assert!(service.lock().await.room_exists(ROOM));
    assert!(!common.lock().unwrap().stop_requested);
    assert_eq!(common.lock().unwrap().turn_countdown, 17);
    assert!(receiver.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_already_elapsed_before_scheduling_does_not_wait_again() {
    let (service, senders, mut receiver, token, common) = fixture().await;
    tokio::time::advance(GRACE + Duration::from_secs(1)).await;
    let task = schedule_abandoned_room_cleanup(service.clone(), senders, token, GRACE).await;
    assert_expired(&service, &mut receiver, &common, task).await;
}
