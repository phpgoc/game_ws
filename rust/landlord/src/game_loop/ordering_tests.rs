use super::coverage_tests::loop_room;
use super::*;

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("landlord loop progress");
}

async fn ordered_disconnect(phase: LandlordPhase, paused: bool, takeover: bool) {
    let (room, state, states) = loop_room();
    if takeover {
        assert!(room.lock().await.set_session_active_membership(1, true));
    }
    let common = state.lock().unwrap().base.clone();
    {
        let mut game = state.lock().unwrap();
        game.phase = phase;
        game.current_position = 0;
        game.set_turn_countdown(30);
        common.lock().unwrap().paused = paused;
    }
    room.lock().await.disconnect(1);
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::from([(2, sender)])));
    let sending = senders.lock().await;
    let guard = room.lock().await.game_loop_guard("room").unwrap();
    start_game_loop(
        "room".to_owned(),
        state.clone(),
        room.clone(),
        senders.clone(),
        states.clone(),
        guard,
    );

    wait_until(|| state.lock().unwrap().is_away(0)).await;
    assert!(state.try_lock().is_ok(), "game lock held while queuing");
    assert!(common.try_lock().is_ok(), "common lock held while queuing");
    let locked = tokio::time::timeout(Duration::from_millis(40), room.lock())
        .await
        .is_err();
    drop(sending);

    let frame = tokio::time::timeout(Duration::from_secs(2), messages.recv())
        .await
        .unwrap()
        .unwrap();
    let event: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(event["code"], WsCode::AWAY as i32);
    assert_eq!(event["data"]["position"], 0);
    assert_eq!(event["data"]["is_ai_takeover"], takeover);
    common.lock().unwrap().request_stop();
    wait_until(|| !states.lock().unwrap().contains_key("room")).await;
    assert!(
        locked,
        "{phase:?}, paused={paused}, takeover={takeover}: disconnect state and AWAY must commit under one service lock"
    );
}

#[tokio::test]
async fn disconnected_call_away_is_ordered() {
    ordered_disconnect(LandlordPhase::CallLandlord, false, false).await;
}

#[tokio::test]
async fn disconnected_play_away_is_ordered() {
    ordered_disconnect(LandlordPhase::Play, false, false).await;
}

#[tokio::test]
async fn disconnected_paused_takeover_away_is_ordered() {
    ordered_disconnect(LandlordPhase::Play, true, true).await;
}
