use super::tests::request;
use super::*;
use serde_json::json;

#[tokio::test]
async fn background_action_keeps_service_locked_until_its_state_is_queued() {
    let mut handler = NiangniangHandler::default();
    let mut service = RoomService::default();
    for session in 1..=4 {
        request(
            &mut handler,
            &mut service,
            session,
            Routes::JOIN as i32,
            json!({"name":format!("p{session}"),"password":"ordered","game_id":13}),
        );
    }
    request(
        &mut handler,
        &mut service,
        1,
        Routes::START as i32,
        json!({}),
    );
    let round = handler.state("ordered").unwrap();
    let common = service.room_common_state("ordered").unwrap();
    let position = round.lock().unwrap().core.state_for(0).current_position as usize;
    let before = round.lock().unwrap().core.state_for(position).hand.len();
    common.lock().unwrap().away_positions.insert(position);
    let service = Arc::new(AsyncMutex::new(service));
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders: SessionSenders = Arc::new(AsyncMutex::new([(position as u64 + 1, sender)].into()));
    let sending = senders.lock().await;
    let guard = service.lock().await.game_loop_guard("ordered").unwrap();
    start_loop(
        "ordered".into(),
        common.clone(),
        round.clone(),
        service.clone(),
        senders.clone(),
        handler.states.clone(),
        guard,
    );
    let after = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let count = round.lock().unwrap().core.state_for(position).hand.len();
            if count < before {
                break count;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        round.try_lock().is_ok(),
        "no synchronous guard may cross queue waiting"
    );
    let locked = tokio::time::timeout(Duration::from_millis(40), service.lock())
        .await
        .is_err();
    drop(sending);
    let frame = tokio::time::timeout(Duration::from_secs(2), messages.recv())
        .await
        .unwrap()
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(state["data"]["hand"].as_array().unwrap().len(), after);
    common.lock().unwrap().stop_requested = true;
    tokio::time::timeout(Duration::from_secs(2), async {
        while handler.state("ordered").is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        locked,
        "a newer request must wait until the older AI snapshot is queued"
    );
}
