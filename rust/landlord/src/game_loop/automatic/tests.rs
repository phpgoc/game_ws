use super::*;
use crate::game_loop::coverage_tests::loop_room;
use std::task::Poll;

type TestRoom = (
    Arc<Mutex<RoomService>>,
    State,
    Common,
    SessionSenders,
    tokio::sync::mpsc::Receiver<tokio_tungstenite::tungstenite::Message>,
);

async fn fixture(controlled: bool) -> TestRoom {
    let (room, state, _) = loop_room();
    room.lock().await.set_session_active_membership(1, true);
    let common = state.lock().unwrap().base.clone();
    {
        let mut game = state.lock().unwrap();
        game.generate_card_with_seed(708_201);
        game.phase = LandlordPhase::CallLandlord;
        game.set_turn_countdown(0);
        if controlled {
            let mut base = common.lock().unwrap();
            base.mark_ai_takeover_position(0);
            base.mark_away(0);
        }
    }
    let (sender, messages, _) = ws_common::session_sender_channel(16);
    let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    (room, state, common, senders, messages)
}

fn facts(state: &State) -> serde_json::Value {
    let state = state.lock().unwrap();
    let base = state.base.lock().unwrap();
    serde_json::json!({
        "phase":state.phase as i32,"position":state.current_position,"score":state.score,
        "calls":&state.call_history,"pending":&state.current_play,"hands":&state.hands,
        "signal_used":state.ai_bomb_signal_used,"signal_position":state.ai_bomb_signal_position,
        "signal_cards":&state.ai_bomb_signal_benchmark,"action_received":base.action_received,
        "countdown":base.turn_countdown,"away":&base.away_positions,
        "takeover":&base.ai_takeover_positions,"members":&base.member_positions,
        "paused":base.paused,"stopped":base.stop_requested(),
    })
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Pause,
    Stop,
    Replace,
    Phase,
    Human,
    Membership,
    Control,
}

fn apply(change: Change, room: &mut RoomService, state: &State, common: &Common) -> Option<Common> {
    match change {
        Change::Pause => {
            common.lock().unwrap().pause();
        }
        Change::Stop => {
            common.lock().unwrap().request_stop();
        }
        Change::Replace => {
            return room.reset_room_common_state_for_new_game("room");
        }
        Change::Phase => {
            state.lock().unwrap().phase = LandlordPhase::Play;
        }
        Change::Human => {
            let mut game = state.lock().unwrap();
            game.score = 1;
            game.call_history.push((0, 1));
            game.set_action_received(true);
        }
        Change::Membership => {
            assert!(room.set_session_active_membership(1, false));
        }
        Change::Control => {
            common.lock().unwrap().clear_ai_takeover_position(0);
        }
    }
    None
}

fn expected(change: Change) -> Step {
    match change {
        Change::Stop | Change::Replace => Step::Stop,
        Change::Pause | Change::Phase | Change::Control => Step::Retry,
        Change::Human | Change::Membership => Step::Continue,
    }
}

#[tokio::test]
async fn promotion_rechecks_state_and_membership_after_waiting_for_service() {
    for change in [
        Change::Pause,
        Change::Stop,
        Change::Replace,
        Change::Phase,
        Change::Human,
        Change::Membership,
    ] {
        let (room, state, common, senders, mut messages) = fixture(false).await;
        let context = Context::new("room", &state, &room, &senders, &common);
        let mut holding = room.lock().await;
        let before_wait = facts(&state);
        let action = context.prepare(WaitingTurn {
            phase: LandlordPhase::CallLandlord,
            position: 0,
        });
        tokio::pin!(action);
        assert!(matches!(
            futures_util::poll!(action.as_mut()),
            Poll::Pending
        ));
        assert_eq!(
            facts(&state),
            before_wait,
            "promotion mutated state before service lock"
        );
        let replacement = apply(change, &mut holding, &state, &common);
        let before = facts(&state);
        drop(holding);
        assert_eq!(action.await, expected(change), "{change:?}");
        assert_eq!(facts(&state), before, "{change:?}");
        assert!(matches!(
            messages.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        if let Some(replacement) = replacement {
            assert!(Arc::ptr_eq(
                &room.lock().await.room_common_state("room").unwrap(),
                &replacement
            ));
        }
    }
}

#[tokio::test]
async fn prepared_action_rechecks_lifecycle_and_control_after_waiting_for_service() {
    for change in [
        Change::Pause,
        Change::Stop,
        Change::Replace,
        Change::Phase,
        Change::Human,
        Change::Control,
    ] {
        let (room, state, common, senders, mut messages) = fixture(true).await;
        let plan = prepare_ai_action(&state).await.unwrap();
        let context = Context::new("room", &state, &room, &senders, &common);
        let mut holding = room.lock().await;
        let before_wait = facts(&state);
        let action = context.commit(
            WaitingTurn {
                phase: LandlordPhase::CallLandlord,
                position: 0,
            },
            Some(plan),
        );
        tokio::pin!(action);
        assert!(matches!(
            futures_util::poll!(action.as_mut()),
            Poll::Pending
        ));
        assert_eq!(
            facts(&state),
            before_wait,
            "action mutated state before service lock"
        );
        let replacement = apply(change, &mut holding, &state, &common);
        let before = facts(&state);
        drop(holding);
        assert_eq!(action.await, expected(change), "{change:?}");
        assert_eq!(facts(&state), before, "{change:?}");
        assert!(matches!(
            messages.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        if let Some(replacement) = replacement {
            assert!(Arc::ptr_eq(
                &room.lock().await.room_common_state("room").unwrap(),
                &replacement
            ));
        }
    }
}

#[tokio::test]
async fn human_countdown_does_not_wait_for_an_outbound_queue_without_events() {
    let (room, state, common, senders, mut messages) = fixture(false).await;
    state.lock().unwrap().set_turn_countdown(3);
    let _sending = senders.lock().await;
    let context = Context::new("room", &state, &room, &senders, &common);
    let turn = WaitingTurn {
        phase: LandlordPhase::CallLandlord,
        position: 0,
    };
    {
        let action = context.prepare(turn);
        tokio::pin!(action);
        assert!(matches!(
            futures_util::poll!(action.as_mut()),
            Poll::Ready(Step::Continue)
        ));
    }
    {
        let action = context.commit(turn, None);
        tokio::pin!(action);
        assert!(matches!(
            futures_util::poll!(action.as_mut()),
            Poll::Ready(Step::Retry)
        ));
    }
    assert!(room.try_lock().is_ok());
    let game = state.lock().unwrap();
    assert_eq!(game.turn_countdown(), 2);
    assert!(!game.action_received());
    assert!(!game.is_away(0));
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn promotion_publishes_control_before_computing_an_action() {
    let (room, state, _) = loop_room();
    room.lock().await.set_session_active_membership(1, true);
    let common = state.lock().unwrap().base.clone();
    {
        let mut game = state.lock().unwrap();
        game.phase = LandlordPhase::CallLandlord;
        game.set_turn_countdown(0);
    }
    let (sender, mut messages, _) = ws_common::session_sender_channel(16);
    let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let holding = senders.lock().await;
    let context = Context::new("room", &state, &room, &senders, &common);
    let preparing = context.prepare(WaitingTurn {
        phase: LandlordPhase::CallLandlord,
        position: 0,
    });
    tokio::pin!(preparing);
    assert!(matches!(
        futures_util::poll!(preparing.as_mut()),
        Poll::Pending
    ));
    {
        let game = state.lock().unwrap();
        assert!(game.is_away(0));
        assert!(game.is_ai_takeover_position(0));
        assert!(!game.action_received());
        assert!(game.call_history.is_empty());
    }
    assert!(state.try_lock().is_ok());
    assert!(common.try_lock().is_ok());
    assert!(
        tokio::time::timeout(Duration::from_millis(40), room.lock())
            .await
            .is_err()
    );
    drop(holding);
    assert_eq!(preparing.await, Step::Continue);
    let frame = messages.recv().await.unwrap();
    let value: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(value["code"], WsCode::AWAY as i32);
    assert_eq!(value["data"]["is_ai_takeover"], true);
}
