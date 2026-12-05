use super::*;
use crate::game_loop::coverage_tests::loop_room;
use futures_util::poll;

fn waiting(state: &State) -> WaitingTurn {
    WaitingTurn::capture(state)
}

#[tokio::test]
async fn pause_round_trip_cancels_queued_human_tick_and_timeout_promotion() {
    for phase in [LandlordPhase::CallLandlord, LandlordPhase::Play] {
        for seconds in [0, 3] {
            for prepare in [true, false] {
                let (service, state, _) = loop_room();
                service.lock().await.set_session_active_membership(1, true);
                let common = state.lock().unwrap().base.clone();
                {
                    let mut state = state.lock().unwrap();
                    state.generate_card_with_seed(708_301);
                    state.phase = phase;
                    state.set_turn_countdown(seconds);
                }
                let (sender, mut messages, _) = ws_common::session_sender_channel(16);
                let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
                let context = Context::new("room", &state, &service, &senders, &common);
                let turn = waiting(&state);
                let holding = service.lock().await;
                let action = async {
                    if prepare {
                        context.prepare(turn).await
                    } else {
                        context.commit(turn, None).await
                    }
                };
                tokio::pin!(action);
                assert!(poll!(&mut action).is_pending());
                {
                    let mut base = common.lock().unwrap();
                    base.pause();
                    base.resume();
                }
                drop(holding);
                let result = action.await;
                let game = state.lock().unwrap();
                assert_eq!(result, Step::Retry, "{phase:?}, {seconds}, {prepare}");
                assert_eq!(game.turn_countdown(), seconds);
                assert!(!game.action_received());
                assert!(!game.is_away(0));
                assert!(!game.is_ai_takeover_position(0));
                assert!(messages.try_recv().is_err());
                drop(game);
                if seconds > 0 {
                    let fresh = waiting(&state);
                    assert_eq!(context.prepare(fresh).await, Step::Continue);
                    assert_eq!(context.commit(fresh, None).await, Step::Retry);
                    assert_eq!(state.lock().unwrap().turn_countdown(), seconds - 1);
                    assert!(messages.try_recv().is_err());
                }
            }
        }
    }
}

#[tokio::test]
async fn a_new_window_at_the_same_seat_cannot_spend_the_previous_wait() {
    for change in 0..4 {
        let (service, state, _) = loop_room();
        let common = state.lock().unwrap().base.clone();
        {
            let mut game = state.lock().unwrap();
            game.generate_card_with_seed(708_302);
            game.phase = LandlordPhase::Play;
            game.set_turn_countdown(3);
        }
        let senders = Arc::new(Mutex::new(HashMap::new()));
        let context = Context::new("room", &state, &service, &senders, &common);
        let turn = waiting(&state);
        let holding = service.lock().await;
        let action = context.commit(turn, None);
        tokio::pin!(action);
        assert!(poll!(&mut action).is_pending());
        {
            let mut game = state.lock().unwrap();
            match change {
                0 => game.settlement_round += 1,
                1 => game.call_history.extend([(0, 0), (1, 0), (2, 1)]),
                2 => game.play_history.extend([
                    LandlordPlayRecord {
                        position: 0,
                        cards: vec![1],
                        benchmark: vec![],
                    },
                    LandlordPlayRecord {
                        position: 1,
                        cards: vec![],
                        benchmark: vec![1],
                    },
                    LandlordPlayRecord {
                        position: 2,
                        cards: vec![],
                        benchmark: vec![1],
                    },
                ]),
                _ => game.set_turn_countdown(30),
            }
        }
        let seconds = state.lock().unwrap().turn_countdown();
        drop(holding);
        assert_eq!(action.await, Step::Retry, "change {change}");
        let game = state.lock().unwrap();
        assert_eq!(game.turn_countdown(), seconds);
        assert!(!game.action_received());
        assert!(!game.is_away(0));
    }
}

#[tokio::test]
async fn another_seats_presence_and_repeated_resume_keep_the_current_tick() {
    let (service, state, _) = loop_room();
    let common = state.lock().unwrap().base.clone();
    {
        let mut game = state.lock().unwrap();
        game.phase = LandlordPhase::CallLandlord;
        game.set_turn_countdown(3);
    }
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let context = Context::new("room", &state, &service, &senders, &common);
    let turn = waiting(&state);
    {
        let mut base = common.lock().unwrap();
        base.mark_away(1);
        base.clear_away_position(1);
        base.resume();
    }
    assert_eq!(context.prepare(turn).await, Step::Continue);
    assert_eq!(context.commit(turn, None).await, Step::Retry);
    assert_eq!(state.lock().unwrap().turn_countdown(), 2);
}
