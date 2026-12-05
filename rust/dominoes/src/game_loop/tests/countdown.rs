use super::*;
use share_type_public::{GameId, Routes, WsRequest};
use ws_common::GameSettings;

const ROOM: &str = "dominoes-countdown";

fn table(phase: DominoesPhase) -> (RoomService, crate::game::StateHandle) {
    let mut room = RoomService::default();
    for session in 1..=3 {
        room.handle_common_request(
            session,
            &WsRequest {
                route: Routes::JOIN as i32,
                data: serde_json::json!({"name":format!("P{session}"),"password":ROOM,
                    "game_id":GameId::DOMINOES as i32}),
            },
            GameId::DOMINOES,
            || (GameSettings::new(3, 4), Default::default()),
        )
        .unwrap();
    }
    let common = room.room_common_state(ROOM).unwrap();
    let mut round = DominoesRoundState::new_with_seed(
        common,
        DominoesRule::Simple,
        DominoesNoPlayableTiles::PassWithoutDraw,
        35,
        11,
    )
    .unwrap();
    if phase == DominoesPhase::StarterSelection {
        round.start_new_game_pending().unwrap();
    } else {
        round.start_new_game().unwrap();
        round.phase = phase;
    }
    round.remaining_seconds = 1;
    let state = crate::game_state::DominoesGameState::new(round);
    let inner = Arc::clone(&state.inner);
    room.set_room_game_state(ROOM, Box::new(state));
    (room, inner)
}

fn common_request(room: &mut RoomService, route: Routes) {
    let dispatch = room
        .handle_common_request(
            1,
            &WsRequest {
                route: route as i32,
                data: serde_json::Value::Null,
            },
            GameId::DOMINOES,
            || (GameSettings::new(3, 4), Default::default()),
        )
        .unwrap();
    assert!(!dispatch.messages.is_empty());
}

fn check_brief_pause(phase: DominoesPhase) {
    for seconds in [1, 7] {
        let (mut room, state) = table(phase);
        state.lock().unwrap().remaining_seconds = seconds;
        let scheduled = {
            let mut state = state.lock().unwrap();
            let mut dispatch = Dispatch::default();
            let LoopStep::Countdown(scheduled) =
                advance_loop(&mut state, &room, ROOM, None, &mut dispatch)
            else {
                panic!("active window must schedule a countdown: {phase:?}");
            };
            assert!(dispatch.messages.is_empty());
            scheduled
        };
        let before = serde_json::to_value(state.lock().unwrap().table_snapshot()).unwrap();
        common_request(&mut room, Routes::PAUSE);
        common_request(&mut room, Routes::RESUME);
        assert_eq!(
            serde_json::to_value(state.lock().unwrap().table_snapshot()).unwrap(),
            before,
            "pause and resume must preserve the public turn revision and remaining time"
        );
        let mut state = state.lock().unwrap();
        assert!(!state.base.lock().unwrap().paused);
        let mut dispatch = Dispatch::default();
        let step = advance_loop(&mut state, &room, ROOM, Some(scheduled), &mut dispatch);
        assert_eq!(
            serde_json::to_value(state.table_snapshot()).unwrap(),
            before,
            "{phase:?}: a sleep started before pause must not consume the resumed window"
        );
        assert!(dispatch.messages.is_empty());
        let LoopStep::Countdown(current) = step else {
            panic!("resumed window still needs a full tick")
        };
        let _ = advance_loop(&mut state, &room, ROOM, Some(current), &mut dispatch);
        assert_ne!(
            serde_json::to_value(state.table_snapshot()).unwrap(),
            before,
            "{phase:?}: a fresh full tick must still advance the game"
        );
        assert!(!dispatch.messages.is_empty());
        if seconds > 1 {
            assert_eq!(state.remaining_seconds, seconds - 1);
        }
    }
}

#[test]
fn brief_pause_keeps_starter_selection_time() {
    check_brief_pause(DominoesPhase::StarterSelection);
}

#[test]
fn brief_pause_keeps_manual_play_time() {
    check_brief_pause(DominoesPhase::Play);
}

#[test]
fn brief_pause_keeps_round_transition_time() {
    check_brief_pause(DominoesPhase::RoundOver);
}

#[test]
fn another_seats_presence_changes_do_not_cancel_the_countdown() {
    let (mut room, state) = table(DominoesPhase::Play);
    let scheduled = Countdown::current(&state.lock().unwrap());
    let position = state.lock().unwrap().current_position;
    let common = room.room_common_state(ROOM).unwrap();
    {
        let mut common = common.lock().unwrap();
        let other = (position + 1) % 3;
        common.mark_away(other);
        common.clear_away_position(other);
    }
    // 重复 RESUME 未改变暂停状态，不应取消正常的当前手计时。
    common_request(&mut room, Routes::RESUME);
    let mut state = state.lock().unwrap();
    assert!(scheduled.matches(&state));
    let mut dispatch = Dispatch::default();
    let _ = advance_loop(&mut state, &room, ROOM, Some(scheduled), &mut dispatch);
    assert_eq!(state.placements.len(), 1);
    assert!(!dispatch.messages.is_empty());
}

#[tokio::test]
async fn pause_while_an_expired_tick_waits_for_the_room_lock_discards_only_that_tick() {
    use futures_util::poll;
    use tokio::sync::Semaphore;
    use ws_common::session_sender_channel;
    let (room, state) = table(DominoesPhase::Play);
    let scheduled = Countdown::current(&state.lock().unwrap());
    let before = serde_json::to_value(state.lock().unwrap().table_snapshot()).unwrap();
    let common = room.room_common_state(ROOM).unwrap();
    let (sender, mut receiver, _) = session_sender_channel(32);
    let game = GameLoop {
        key: ROOM.to_owned(),
        states: Arc::new(Mutex::new(std::collections::HashMap::from([(
            ROOM.to_owned(),
            Arc::clone(&state),
        )]))),
        state,
        common,
        service: Arc::new(AsyncMutex::new(room)),
        senders: Arc::new(AsyncMutex::new(std::collections::HashMap::from([(
            1, sender,
        )]))),
    };
    let mut locked = game.service.lock().await;
    let waiting = game.advance(
        Some(scheduled),
        Arc::new(Semaphore::new(1)),
        |_, _, legal| legal[0],
    );
    tokio::pin!(waiting);
    assert!(
        poll!(&mut waiting).is_pending(),
        "old tick must already be waiting for the room lock"
    );
    common_request(&mut locked, Routes::PAUSE);
    common_request(&mut locked, Routes::RESUME);
    drop(locked);
    let step = tokio::time::timeout(Duration::from_secs(2), &mut waiting)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(game.state.lock().unwrap().table_snapshot()).unwrap(),
        before
    );
    assert!(receiver.try_recv().is_err());
    let LoopStep::Countdown(current) = step else {
        panic!("fresh countdown required")
    };
    tokio::time::timeout(
        Duration::from_secs(2),
        game.advance(Some(current), Arc::new(Semaphore::new(1)), |_, _, legal| {
            legal[0]
        }),
    )
    .await
    .unwrap();
    assert_eq!(game.state.lock().unwrap().placements.len(), 1);
    assert!(receiver.try_recv().is_ok());
}
