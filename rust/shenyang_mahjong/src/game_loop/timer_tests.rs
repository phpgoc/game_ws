use super::{coverage_tests::loop_room, *};
use share_type_public::{GameId, Routes};
use ws_common::{ClientRequest, Dispatch};

use crate::game_setting::build_shenyang_mahjong_settings;

fn prepare_turn(game: &mut ShenyangMahjongLoopState) {
    game.phase = ShenyangMahjongPhase::Play;
    game.hands = HashMap::from([
        (0, vec![4, 5, 6, 11, 12, 13, 21, 22, 23, 31, 31, 32, 33, 34]),
        (1, vec![2, 3, 7, 8, 9, 11, 14, 17, 21, 24, 27, 35, 35]),
        (2, vec![4, 4, 7, 8, 9, 11, 14, 17, 21, 24, 27, 35, 35]),
        (3, vec![1, 2, 3, 7, 8, 9, 11, 14, 17, 21, 24, 27, 36]),
    ]);
    game.discards = (0..4).map(|position| (position, Vec::new())).collect();
    game.wall = vec![37];
    game.last_drawn_tile = Some(4);
    game.set_turn_countdown(1);
}

fn open_claim(room: &RoomService, game: &mut ShenyangMahjongLoopState) {
    assert!(perform_discard(
        room,
        "room",
        game,
        &HashMap::new(),
        &mut Dispatch::default(),
        0,
        4
    ));
    let claim = game
        .claim_window
        .as_ref()
        .expect("discard opens claim window");
    assert!(claim.eligible_positions.contains(&1));
    assert!(claim.eligible_positions.contains(&2));
}

fn tick(
    room: &RoomService,
    game: &mut ShenyangMahjongLoopState,
    scheduled: &LoopWindow,
) -> Dispatch {
    let mut dispatch = Dispatch::default();
    advance_window(
        room,
        "room",
        game,
        &HashMap::new(),
        &mut dispatch,
        scheduled,
    );
    dispatch
}

#[tokio::test]
async fn previous_window_cannot_debit_the_new_claim_or_next_player() {
    let (room, game, _) = loop_room(5);
    let room = room.lock().await;
    let mut game = game.lock().unwrap();
    prepare_turn(&mut game);

    let play_tick = LoopWindow::current(&game);
    open_claim(&room, &mut game);
    let claim_countdown = game.turn_countdown();
    let claim_tick = LoopWindow::current(&game);
    assert_ne!(play_tick.action, claim_tick.action);
    assert!(tick(&room, &mut game, &play_tick).messages.is_empty());
    assert_eq!(game.turn_countdown(), claim_countdown);
    assert_eq!(game.claim_window.as_ref().unwrap().tile, 4);

    let window = game.claim_window.as_mut().unwrap();
    for &position in &window.eligible_positions {
        window.responses.insert(position, ClaimResponse::Pass);
    }
    resolve_claim_window(
        &room,
        "room",
        &mut game,
        &HashMap::new(),
        &mut Dispatch::default(),
    );
    assert!(game.claim_window.is_none());
    assert_eq!(game.current_position, 1);
    assert_eq!(game.last_drawn_tile, Some(37));

    let turn_countdown = game.turn_countdown();
    assert!(tick(&room, &mut game, &claim_tick).messages.is_empty());
    assert_eq!(game.turn_countdown(), turn_countdown);
    let new_tick = LoopWindow::current(&game);
    assert!(tick(&room, &mut game, &new_tick).messages.is_empty());
    assert_eq!(game.turn_countdown(), turn_countdown - 1);
}

#[tokio::test]
async fn partial_claim_response_keeps_the_existing_countdown() {
    let (room, game, _) = loop_room(5);
    let room = room.lock().await;
    let mut game = game.lock().unwrap();
    prepare_turn(&mut game);
    open_claim(&room, &mut game);
    let claim_tick = LoopWindow::current(&game);
    let seconds = game.turn_countdown();
    game.claim_window
        .as_mut()
        .unwrap()
        .responses
        .insert(1, ClaimResponse::Pass);

    assert!(tick(&room, &mut game, &claim_tick).messages.is_empty());
    assert_eq!(game.turn_countdown(), seconds - 1);
    assert!(
        game.claim_window
            .as_ref()
            .unwrap()
            .responses
            .contains_key(&1)
    );
    assert!(
        !game
            .claim_window
            .as_ref()
            .unwrap()
            .responses
            .contains_key(&2)
    );
}

#[tokio::test]
async fn brief_pause_invalidates_the_pending_tick_without_changing_client_context() {
    let (room, game, _) = loop_room(5);
    let mut room = room.lock().await;
    let scheduled = {
        let mut game = game.lock().unwrap();
        prepare_turn(&mut game);
        LoopWindow::current(&game)
    };

    for route in [Routes::PAUSE, Routes::RESUME] {
        room.handle_common_request(
            1,
            &ClientRequest {
                route: route as i32,
                data: serde_json::Value::Null,
            },
            GameId::SHENYANG_MAHJONG,
            build_shenyang_mahjong_settings,
        )
        .expect("pause and resume are common routes");
        assert_eq!(
            game.lock().unwrap().is_paused(),
            matches!(route, Routes::PAUSE)
        );
    }

    let mut game = game.lock().unwrap();
    assert_eq!(game.action_context(), scheduled.action);
    assert!(tick(&room, &mut game, &scheduled).messages.is_empty());
    assert_eq!(game.turn_countdown(), 1);
    let current = LoopWindow::current(&game);
    assert!(tick(&room, &mut game, &current).messages.is_empty());
    assert_eq!(game.turn_countdown(), 0);
    assert!(game.discards.values().all(Vec::is_empty));
}
