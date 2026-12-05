use super::*;
use crate::game_loop::coverage_tests::loop_room;
use crate::game_state::{ClaimWindowKind, ClaimWindowState};
use share_type_public::games::shenyang_mahjong::{ShenyangMahjongMeldKind, WsShenyangMahjongMeld};
use share_type_public::{GameId, Routes};
use ws_common::ClientRequest;

type TestState = Arc<StateMutex<ShenyangMahjongLoopState>>;
type TestRoom = Arc<Mutex<RoomService>>;

#[tokio::test]
async fn unrelated_seat_control_changes_preserve_turn_and_claim_jobs() {
    for claims in [false, true] {
        let (_, state, _) = loop_room(5);
        let mut game = state.lock().unwrap();
        if claims {
            prepare_discard_claim(&mut game, false);
        } else {
            prepare_turn(&mut game);
        }
        let pending = Pending::new(&game, &HashMap::new()).unwrap();
        {
            let mut common = game.base.lock().unwrap();
            common.mark_away(3);
            common.mark_ai_takeover_position(3);
        }
        assert!(Live::matches(&pending.window, &pending.input, &game));
        game.base.lock().unwrap().clear_away_position(3);
        assert!(Live::matches(&pending.window, &pending.input, &game));
    }
}

#[tokio::test]
async fn control_round_trip_keeps_old_turn_and_claim_work_invalid() {
    for claims in [false, true] {
        let (room, state, _) = loop_room(5);
        let position = if claims { 2 } else { 0 };
        let pending = {
            let mut game = state.lock().unwrap();
            if claims {
                prepare_discard_claim(&mut game, false);
            } else {
                prepare_turn(&mut game);
            }
            {
                let mut common = game.base.lock().unwrap();
                common.ai_positions.remove(&position);
                common.set_member_position(position, true);
                common.mark_away(position);
                common.mark_ai_takeover_position(position);
            }
            Pending::new(&game, &HashMap::new()).unwrap()
        };
        assert!(Live::matches(
            &pending.window,
            &pending.input,
            &state.lock().unwrap()
        ));
        {
            let mut room = room.lock().await;
            let common = state.lock().unwrap().base.clone();
            let session = common.lock().unwrap().players[&position].0;
            for route in [Routes::BACK, Routes::AWAY] {
                room.handle_common_request(
                    session,
                    &ClientRequest {
                        route: route as i32,
                        data: serde_json::Value::Null,
                    },
                    GameId::SHENYANG_MAHJONG,
                    crate::game_setting::build_shenyang_mahjong_settings,
                )
                .unwrap();
                assert_eq!(
                    common.lock().unwrap().is_ai_takeover_position(position),
                    matches!(route, Routes::AWAY)
                );
            }
        }
        let game = state.lock().unwrap();
        assert!(!Live::matches(&pending.window, &pending.input, &game));
        let fresh = Pending::new(&game, &HashMap::new()).unwrap();
        assert!(Live::matches(&fresh.window, &fresh.input, &game));
    }
}

async fn finish(
    room: TestRoom,
    state: TestState,
    loops: LoopStateRegistry,
    pending: Pending,
    slots: Arc<Semaphore>,
    decide: impl FnOnce(AutomaticJob) -> Option<AutomaticDecision> + Send + 'static,
) {
    let common = Arc::clone(&state.lock().unwrap().base);
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let configs = HashMap::new();
    Live {
        room_service: &room,
        room_key: "room",
        state: &state,
        common: &common,
        loops: &loops,
        configs: &configs,
        senders: &senders,
    }
    .finish(pending, slots, decide)
    .await;
}

fn prepare_turn(state: &mut ShenyangMahjongLoopState) {
    state.phase = ShenyangMahjongPhase::Play;
    state.current_position = 0;
    state
        .hands
        .insert(0, vec![4, 5, 6, 11, 12, 13, 21, 22, 23, 31, 31, 32, 33, 34]);
    state.discards = (0..4).map(|p| (p, Vec::new())).collect();
    state.last_drawn_tile = Some(4);
    state.wall = vec![37];
    state.set_turn_countdown(30);
    state.base.lock().unwrap().mark_ai_position(0);
}

#[tokio::test]
async fn running_ai_does_not_block_other_rooms_and_times_out_to_legal_discard() {
    let (room, state, loops) = loop_room(5);
    let pending = {
        let mut game = state.lock().unwrap();
        prepare_turn(&mut game);
        Pending::new(&game, &HashMap::new()).unwrap()
    };
    let slots = Arc::new(Semaphore::new(1));
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let task = tokio::spawn(finish(
        Arc::clone(&room),
        Arc::clone(&state),
        Arc::clone(&loops),
        pending,
        Arc::clone(&slots),
        move |_| {
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            None
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut room = room.lock().await;
        room.handle_common_request(10, &ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({"name": "p10", "password": "other", "game_id": GameId::SHENYANG_MAHJONG}),
        }, GameId::SHENYANG_MAHJONG, crate::game_setting::build_shenyang_mahjong_settings).unwrap();
        assert!(room.room_common_state("other").is_some());
        assert!(state.try_lock().unwrap().discards[&0].is_empty());
    }).await.expect("the AI holds neither shared lock");
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.lock().unwrap().discards[&0], [4]);
    assert_eq!(slots.available_permits(), 0);
    release.send(()).unwrap();
    let permit = tokio::time::timeout(Duration::from_secs(1), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.lock().unwrap().discards[&0], [4]);
    drop(permit);
}

fn prepare_discard_claim(state: &mut ShenyangMahjongLoopState, ting: bool) {
    prepare_turn(state);
    state.hands.clear();
    state.melds.clear();
    let meld = |tile| WsShenyangMahjongMeld {
        kind: ShenyangMahjongMeldKind::PENG,
        tiles: vec![tile; 3],
        from_position: Some(3),
        target_tile: Some(tile),
    };
    state
        .hands
        .insert(1, vec![1, 2, 11, 12, 13, 21, 22, 23, 35, 35]);
    state
        .hands
        .insert(2, vec![1, 2, 14, 15, 16, 24, 25, 26, 35, 35]);
    state.melds.insert(1, vec![meld(31)]);
    state.melds.insert(2, vec![meld(32)]);
    state.discards.insert(0, vec![3]);
    state.base.lock().unwrap().mark_ai_position(2);
    if ting {
        state.declare_ting(2);
    }
    state.claim_window = Some(ClaimWindowState {
        tile: 3,
        from_position: 0,
        kind: ClaimWindowKind::Discard,
        eligible_positions: vec![1, 2],
        responses: HashMap::new(),
    });
}

#[tokio::test]
async fn manual_claim_received_during_calculation_invalidates_old_choices() {
    let (room, state, loops) = loop_room(5);
    let pending = {
        let mut game = state.lock().unwrap();
        prepare_discard_claim(&mut game, true);
        Pending::new(&game, &HashMap::new()).unwrap()
    };
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let task = tokio::spawn(finish(
        Arc::clone(&room),
        Arc::clone(&state),
        Arc::clone(&loops),
        pending,
        Arc::new(Semaphore::new(1)),
        move |_| {
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Some(AutomaticDecision::Claims(vec![(2, ClaimResponse::Pass)]))
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .unwrap()
        .unwrap();
    {
        let _room = room.lock().await;
        let mut state = state.lock().unwrap();
        state
            .claim_window
            .as_mut()
            .unwrap()
            .responses
            .insert(1, ClaimResponse::Hu);
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    {
        let game = state.lock().unwrap();
        assert_eq!(
            game.claim_window.as_ref().unwrap().responses,
            HashMap::from([(1, ClaimResponse::Hu)])
        );
    }
    let fresh = Pending::new(&state.lock().unwrap(), &HashMap::new()).unwrap();
    finish(
        room,
        Arc::clone(&state),
        loops,
        fresh,
        Arc::new(Semaphore::new(1)),
        AutomaticJob::decide,
    )
    .await;
    assert_eq!(
        state
            .lock()
            .unwrap()
            .settlement
            .as_ref()
            .unwrap()
            .winner_positions,
        [1, 2]
    );
}

#[tokio::test]
async fn queued_claim_timeout_preserves_ting_hu_and_multi_hu() {
    for ting in [false, true] {
        let (room, state, loops) = loop_room(5);
        let pending = {
            let mut game = state.lock().unwrap();
            prepare_discard_claim(&mut game, ting);
            game.set_turn_countdown(0);
            game.claim_window
                .as_mut()
                .unwrap()
                .responses
                .insert(1, ClaimResponse::Hu);
            Pending::new(&game, &HashMap::new()).unwrap()
        };
        tokio::time::timeout(
            Duration::from_secs(3),
            finish(
                room,
                Arc::clone(&state),
                loops,
                pending,
                Arc::new(Semaphore::new(0)),
                |_| panic!("a queued calculation must not run after the deadline"),
            ),
        )
        .await
        .unwrap();
        let game = state.lock().unwrap();
        assert_eq!(game.settlement.as_ref().unwrap().winner_positions, [1, 2]);
        assert!(!game.is_away(1));
    }
}

#[tokio::test]
async fn pause_and_resume_invalidates_old_automatic_turn() {
    let (room, state, loops) = loop_room(5);
    let pending = {
        let mut game = state.lock().unwrap();
        prepare_turn(&mut game);
        Pending::new(&game, &HashMap::new()).unwrap()
    };
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let task = tokio::spawn(finish(
        Arc::clone(&room),
        Arc::clone(&state),
        Arc::clone(&loops),
        pending,
        Arc::new(Semaphore::new(1)),
        move |_| {
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            None
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .unwrap()
        .unwrap();
    {
        let _room = room.lock().await;
        let mut game = state.lock().unwrap();
        // 模拟同一操作窗口内，暂停和恢复都发生在计算结束前。
        game.pause_revision += 1;
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    let game = state.lock().unwrap();
    assert_eq!(game.phase, ShenyangMahjongPhase::Play);
    assert_eq!(game.current_position, 0);
    assert_eq!(game.turn_countdown(), 30);
    assert!(game.discards[&0].is_empty());
}

#[tokio::test]
async fn replacement_with_same_common_state_invalidates_old_automatic_turn() {
    let (room, state, loops) = loop_room(5);
    let (pending, common) = {
        let mut game = state.lock().unwrap();
        prepare_turn(&mut game);
        (
            Pending::new(&game, &HashMap::new()).unwrap(),
            Arc::clone(&game.base),
        )
    };
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let task = tokio::spawn(finish(
        Arc::clone(&room),
        Arc::clone(&state),
        Arc::clone(&loops),
        pending,
        Arc::new(Semaphore::new(1)),
        move |_| {
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            None
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .unwrap()
        .unwrap();
    let replacement = Arc::new(StateMutex::new(ShenyangMahjongLoopState::new(Arc::clone(
        &common,
    ))));
    {
        let mut room = room.lock().await;
        room.set_room_game_state(
            "room",
            Box::new(
                crate::game_state::ShenyangMahjongGameState::from_loop_state(Arc::clone(
                    &replacement,
                )),
            ),
        );
        loops
            .lock()
            .unwrap()
            .insert("room".to_owned(), Arc::clone(&replacement));
        assert!(room_uses_common_state(&room, "room", &common));
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(state.lock().unwrap().discards[&0].is_empty());
    assert_eq!(
        replacement.lock().unwrap().phase,
        ShenyangMahjongPhase::Start
    );
}
