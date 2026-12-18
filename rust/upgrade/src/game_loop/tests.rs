use std::{collections::HashMap, time::Duration};

use share_type_public::{GameId, Routes, WsJoinRequest};
use upgrade_common::Card;
use ws_common::{ClientRequest, CommonGameState, RoomService, SessionSenders};

use crate::{game_setting::build_upgrade_settings, state::UpgradeGameState};

use super::*;

fn room_with_common(room_key: &str) -> (RoomService, Arc<std::sync::Mutex<CommonGameState>>) {
    let mut room = RoomService::default();
    let request = ClientRequest {
        route: Routes::JOIN as i32,
        data: serde_json::to_value(WsJoinRequest {
            request_id: None,
            rejoin_token: None,
            name: "owner".to_owned(),
            password: room_key.to_owned(),
            game_id: GameId::UPGRADE,
            session_id: String::new(),
            avatar_url: String::new(),
        })
        .expect("serialize upgrade loop join"),
    };
    room.handle_common_request(1, &request, GameId::UPGRADE, build_upgrade_settings)
        .expect("create upgrade loop room");
    let common = room
        .room_common_state(room_key)
        .expect("upgrade loop room common state");
    (room, common)
}

#[test]
fn first_deal_defaults_to_fifteen_seconds_and_never_below_three_times() {
    let defaults = HashMap::new();
    assert_eq!(
        deal_step_delay(&defaults, 0, 100),
        Duration::from_millis(150)
    );
    assert_eq!(
        deal_step_delay(&defaults, 1, 100),
        Duration::from_millis(30)
    );

    let configured = HashMap::from([
        (KEY_FIRST_DEAL_TIME.to_owned(), 2_000),
        (KEY_DEAL_TIME.to_owned(), 2_000),
    ]);
    assert_eq!(
        deal_step_delay(&configured, 0, 100),
        Duration::from_millis(60)
    );
    assert_eq!(
        deal_step_delay(&configured, 1, 100),
        Duration::from_millis(20)
    );
}

#[test]
fn bottom_operation_uses_three_times_the_configured_play_window() {
    assert_eq!(bury_window_time(&HashMap::new()), 90);
    assert_eq!(
        bury_window_time(&HashMap::from([(KEY_PLAY_TIME.to_owned(), 40)])),
        120
    );
}

#[tokio::test]
async fn game_loop_stops_during_a_long_deal_delay() {
    let room_key = "upgrade-stop-during-deal";
    let (room, common) = room_with_common(room_key);
    let mut game = UpgradeGameState::from_common(common);
    game.phase = UpgradePhase::Deal;
    game.deal_queue
        .push_back((0, Card::try_from(2).unwrap().encoded()));
    game.total_deal_count = 1;
    let state = Arc::new(std::sync::Mutex::new(game));
    let room = Arc::new(Mutex::new(room));
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::new()));
    let states = Arc::new(std::sync::Mutex::new(HashMap::from([(
        room_key.to_owned(),
        Arc::clone(&state),
    )])));

    let guard = room.lock().await.game_loop_guard(&room_key).unwrap();
    start_upgrade_game_loop(
        room_key.to_owned(),
        Arc::clone(&state),
        room,
        senders,
        Arc::clone(&states),
        guard,
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while state.lock().unwrap().phase == UpgradePhase::Deal {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("upgrade loop should deal before sleeping");
    state.lock().unwrap().base.lock().unwrap().request_stop();

    tokio::time::timeout(Duration::from_millis(500), async {
        while Arc::strong_count(&state) > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("upgrade loop must release its state during the deal delay");
    assert!(states.lock().unwrap().is_empty());
}

#[tokio::test]
async fn paused_game_loop_does_not_continue_dealing() {
    let room_key = "upgrade-paused-during-deal";
    let (room, common) = room_with_common(room_key);
    common.lock().unwrap().pause();
    let mut game = UpgradeGameState::from_common(common);
    game.phase = UpgradePhase::Deal;
    game.deal_queue
        .push_back((0, Card::try_from(2).unwrap().encoded()));
    game.total_deal_count = 1;
    let state = Arc::new(std::sync::Mutex::new(game));
    let room = Arc::new(Mutex::new(room));
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::new()));
    let states = Arc::new(std::sync::Mutex::new(HashMap::from([(
        room_key.to_owned(),
        Arc::clone(&state),
    )])));

    let guard = room.lock().await.game_loop_guard(&room_key).unwrap();
    start_upgrade_game_loop(
        room_key.to_owned(),
        Arc::clone(&state),
        room,
        senders,
        Arc::clone(&states),
        guard,
    );
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(state.lock().unwrap().dealt_count, 0);
    state.lock().unwrap().base.lock().unwrap().request_stop();
    tokio::time::timeout(Duration::from_millis(500), async {
        while Arc::strong_count(&state) > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("paused upgrade loop must still honor stop requests");
    assert!(states.lock().unwrap().is_empty());
}

#[test]
fn old_loop_cleanup_does_not_remove_recreated_room_state() {
    let old = Arc::new(std::sync::Mutex::new(UpgradeGameState::from_common(
        Arc::new(std::sync::Mutex::new(CommonGameState::new())),
    )));
    let current = Arc::new(std::sync::Mutex::new(UpgradeGameState::from_common(
        Arc::new(std::sync::Mutex::new(CommonGameState::new())),
    )));
    let states = Arc::new(std::sync::Mutex::new(HashMap::from([(
        "same-name".to_owned(),
        Arc::clone(&current),
    )])));

    remove_registered_state_if_same(&states, "same-name", &old);

    assert!(
        states
            .lock()
            .unwrap()
            .get("same-name")
            .is_some_and(|state| Arc::ptr_eq(state, &current))
    );
}

#[tokio::test]
async fn stale_loop_does_not_advance_a_recreated_room() {
    let room_key = "upgrade-recreated-room";
    let (room, current_common) = room_with_common(room_key);
    let old_common = Arc::new(std::sync::Mutex::new(CommonGameState::new()));
    let mut old_game = UpgradeGameState::from_common(old_common);
    old_game.phase = UpgradePhase::Deal;
    old_game
        .deal_queue
        .push_back((0, Card::try_from(2).unwrap().encoded()));
    old_game.total_deal_count = 1;
    let old_state = Arc::new(std::sync::Mutex::new(old_game));
    let states = Arc::new(std::sync::Mutex::new(HashMap::from([(
        room_key.to_owned(),
        Arc::clone(&old_state),
    )])));
    let room_service = Arc::new(Mutex::new(room));

    let guard = room_service
        .lock()
        .await
        .game_loop_guard(&room_key)
        .unwrap();
    start_upgrade_game_loop(
        room_key.to_owned(),
        Arc::clone(&old_state),
        Arc::clone(&room_service),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::clone(&states),
        guard,
    );
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(old_state.lock().unwrap().dealt_count, 0);
    assert!(states.lock().unwrap().is_empty());
    assert!(
        room_service
            .lock()
            .await
            .room_common_state(room_key)
            .is_some_and(|common| Arc::ptr_eq(&common, &current_common))
    );
}

#[tokio::test]
async fn manually_started_round_survives_the_settlement_delay() {
    let room_key = "upgrade-manual-next-round";
    let (room, common) = room_with_common(room_key);
    let mut game = UpgradeGameState::from_common(common);
    game.phase = UpgradePhase::Settlement;
    game.deal_queue
        .push_back((0, Card::try_from(2).unwrap().encoded()));
    game.total_deal_count = 1;
    let state = Arc::new(std::sync::Mutex::new(game));
    let states = Arc::new(std::sync::Mutex::new(HashMap::from([(
        room_key.to_owned(),
        Arc::clone(&state),
    )])));

    let guard = room.game_loop_guard(&room_key).unwrap();
    start_upgrade_game_loop(
        room_key.to_owned(),
        Arc::clone(&state),
        Arc::new(Mutex::new(room)),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::clone(&states),
        guard,
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    state.lock().unwrap().phase = UpgradePhase::Deal;

    tokio::time::timeout(Duration::from_secs(4), async {
        while state.lock().unwrap().dealt_count == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("manually started upgrade round must keep its game loop");

    state.lock().unwrap().base.lock().unwrap().request_stop();
}
