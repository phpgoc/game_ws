use super::*;
use crate::game_state::LandlordPlayRecord;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) fn build_state(
    room: &mut RoomService,
    key: &str,
    phase: LandlordPhase,
) -> LoopStateHandle {
    let common = room.room_common_state(key).unwrap();
    let mut game = LandlordLoopState::new(common);
    game.generate_card_with_seed(706_101);
    game.phase = phase;
    game.set_turn_countdown(11);
    if phase == LandlordPhase::Play {
        game.landlord_position = Some(0);
        game.score = 2;
        game.call_history = vec![(0, 2), (1, 0), (2, 0)];
        // 地主先领 1，下家过牌，末家以 2 跟牌；当前地主可跟 3／4 或过牌。
        game.hands = HashMap::from([
            (0, (3..=21).collect()),
            (1, (22..=38).collect()),
            (2, (39..=54).collect()),
        ]);
        game.hidden_cards = vec![19, 20, 21];
        game.last_play_position = 2;
        game.last_play = vec![2];
        game.play_history = vec![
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
                cards: vec![2],
                benchmark: vec![1],
            },
        ];
    }
    let state = Arc::new(std::sync::Mutex::new(game));
    room.set_room_game_state(
        key,
        Box::new(LandlordGameState::from_loop_state(state.clone())),
    );
    state
}

fn fixture(phase: LandlordPhase) -> (RoomService, LandlordGameHandler, LoopStateHandle) {
    let mut room = RoomService::default();
    for session in 1..=3 {
        room.connect(session);
        room.handle_common_request(session, &ClientRequest {
            route: Routes::JOIN as i32,
            data: json!({"name":format!("P{}",session-1),"password":"pending","game_id":GameId::LANDLORD as i32}),
        }, GameId::LANDLORD, build_landlord_settings).unwrap();
    }
    let state = build_state(&mut room, "pending", phase);
    let handler = LandlordGameHandler::default();
    handler
        .loop_states
        .lock()
        .unwrap()
        .insert("pending".into(), state.clone());
    (room, handler, state)
}

pub(super) fn facts(state: &LoopStateHandle) -> Value {
    let game = state.lock().unwrap();
    json!({
        "phase": game.phase as i32, "position":game.current_position,
        "score":game.score, "scores":&game.player_scores, "calls":&game.call_history,
        "hands":&game.hands, "hidden":&game.hidden_cards, "pending":&game.current_play,
        "last":&game.last_play, "last_position":game.last_play_position,
        "history":game.play_history.iter().map(|record|(record.position,&record.cards,&record.benchmark)).collect::<Vec<_>>(),
        "countdown":game.turn_countdown(), "action_received":game.action_received(),
    })
}

fn assert_response(dispatch: &Dispatch, route: i32, expected: WsResponseCode) {
    let response = dispatch
        .messages
        .iter()
        .find_map(|message| match &message.payload {
            OutboundPayload::Response(RequestResponse::WithoutData(response))
                if response.route == route =>
            {
                Some(response)
            }
            _ => None,
        })
        .expect("request response");
    assert_eq!(response.code as i32, expected as i32);
    if expected as i32 == WsResponseCode::NO_PERMISSION as i32 {
        assert_eq!(
            dispatch.messages.len(),
            1,
            "rejection must not emit another room event"
        );
    }
}

#[test]
fn expired_bid_rejects_without_mutation_and_allows_a_new_operation_window() {
    for score in [0, 3] {
        assert_expired_operation(LandlordPhase::CallLandlord, json!({"score": score}));
    }
}

#[test]
fn expired_play_rejects_without_mutation_and_allows_a_new_operation_window() {
    for cards in [vec![3], vec![]] {
        assert_expired_operation(LandlordPhase::Play, json!({"cards": cards}));
    }
}

fn assert_expired_operation(phase: LandlordPhase, data: Value) {
    let (mut room, mut handler, state) = fixture(phase);
    let route = if phase == LandlordPhase::CallLandlord {
        LandlordRoutes::CALL_LANDLORD as i32
    } else {
        Routes::PLAY as i32
    };
    let common = room.room_common_state("pending").unwrap();
    state.lock().unwrap().set_turn_countdown(0);
    let before = facts(&state);
    let rejected = handler.handle_game_request(
        &mut room,
        1,
        ClientRequest {
            route,
            data: data.clone(),
        },
    );
    assert_response(&rejected, route, WsResponseCode::NO_PERMISSION);
    assert_eq!(
        facts(&state),
        before,
        "an expired request must not change the turn"
    );
    assert!(Arc::ptr_eq(
        &common,
        &room.room_common_state("pending").unwrap()
    ));
    assert!(Arc::ptr_eq(&state, &handler.loop_state("pending").unwrap()));

    // 正常开放的操作窗口仍接受同一个合法请求，不能误伤叫分、出牌和过牌。
    state.lock().unwrap().set_turn_countdown(1);
    let accepted = handler.handle_game_request(&mut room, 1, ClientRequest { route, data });
    assert_response(&accepted, route, WsResponseCode::OK);
    assert!(state.lock().unwrap().action_received());
}

#[tokio::test]
async fn expired_bid_rejection_keeps_the_timeout_action_available() {
    expired_operation_continues(LandlordPhase::CallLandlord).await;
}

#[tokio::test]
async fn expired_play_rejection_keeps_the_timeout_action_available() {
    expired_operation_continues(LandlordPhase::Play).await;
}

async fn expired_operation_continues(phase: LandlordPhase) {
    let (mut room, mut handler, state) = fixture(phase);
    let (route, data) = if phase == LandlordPhase::CallLandlord {
        (LandlordRoutes::CALL_LANDLORD as i32, json!({"score": 3}))
    } else {
        (Routes::PLAY as i32, json!({"cards": [3]}))
    };
    state.lock().unwrap().set_turn_countdown(0);
    let before = facts(&state);
    let rejected = handler.handle_game_request(&mut room, 1, ClientRequest { route, data });
    assert_response(&rejected, route, WsResponseCode::NO_PERMISSION);
    assert_eq!(facts(&state), before);

    let room = Arc::new(Mutex::new(room));
    let guard = room.lock().await.game_loop_guard("pending").unwrap();
    start_game_loop(
        "pending".into(),
        state.clone(),
        room.clone(),
        Arc::new(Mutex::new(HashMap::new())),
        handler.loop_states.clone(),
        guard,
    );
    wait_until(|| state.lock().unwrap().current_position == 1).await;
    {
        let game = state.lock().unwrap();
        assert!(game.is_away(0));
        assert!(!game.action_received());
        assert!(game.current_play.is_empty());
        if phase == LandlordPhase::CallLandlord {
            assert_eq!(game.call_history, vec![(0, 0)]);
            assert_eq!(game.score, 0);
        } else {
            assert_eq!(game.play_history.len(), 4);
            assert!(game.play_history.last().unwrap().cards.is_empty());
            assert_eq!(game.hands[&0], (3..=21).collect::<Vec<_>>());
        }
    }
    let data = if phase == LandlordPhase::CallLandlord {
        json!({"score": 1})
    } else {
        json!({"cards": []})
    };
    let accepted =
        handler.handle_game_request(&mut *room.lock().await, 2, ClientRequest { route, data });
    assert_response(&accepted, route, WsResponseCode::OK);
    state.lock().unwrap().request_stop();
    wait_until(|| !handler.loop_states.lock().unwrap().contains_key("pending")).await;
}

pub(super) async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pending action consumed");
}

async fn pending_play(first: Vec<i32>, duplicate: Vec<i32>) {
    let (mut room, mut handler, state) = fixture(LandlordPhase::Play);
    let first_response = handler.handle_game_request(
        &mut room,
        1,
        ClientRequest {
            route: Routes::PLAY as i32,
            data: json!({"cards":first}),
        },
    );
    assert_response(&first_response, Routes::PLAY as i32, WsResponseCode::OK);
    let before = facts(&state);
    let rejected = handler.handle_game_request(
        &mut room,
        1,
        ClientRequest {
            route: Routes::PLAY as i32,
            data: json!({"cards":duplicate}),
        },
    );
    assert_response(
        &rejected,
        Routes::PLAY as i32,
        WsResponseCode::NO_PERMISSION,
    );
    assert_eq!(facts(&state), before);
    let room = Arc::new(Mutex::new(room));
    let guard = room.lock().await.game_loop_guard("pending").unwrap();
    start_game_loop(
        "pending".into(),
        state.clone(),
        room.clone(),
        Arc::new(Mutex::new(HashMap::new())),
        handler.loop_states.clone(),
        guard,
    );
    wait_until(|| state.lock().unwrap().current_position == 1).await;
    {
        let game = state.lock().unwrap();
        assert_eq!(game.play_history.len(), 4);
        assert_eq!(game.play_history.last().unwrap().cards, first);
        assert_eq!(game.play_history.last().unwrap().benchmark, vec![2]);
        assert_eq!(game.hands[&0].len(), 19 - first.len());
        assert!(game.hands[&0].iter().all(|card| !first.contains(card)));
        assert!(!game.action_received());
        assert!(game.current_play.is_empty());
    }
    let next = handler.handle_game_request(
        &mut *room.lock().await,
        2,
        ClientRequest {
            route: Routes::PLAY as i32,
            data: json!({"cards":[]}),
        },
    );
    assert_response(&next, Routes::PLAY as i32, WsResponseCode::OK);
    state.lock().unwrap().request_stop();
    wait_until(|| !handler.loop_states.lock().unwrap().contains_key("pending")).await;
}

async fn pending_bid(first: u8, duplicate: u8) {
    let (mut room, mut handler, state) = fixture(LandlordPhase::CallLandlord);
    let route = LandlordRoutes::CALL_LANDLORD as i32;
    let accepted = handler.handle_game_request(
        &mut room,
        1,
        ClientRequest {
            route,
            data: json!({"score":first}),
        },
    );
    assert_response(&accepted, route, WsResponseCode::OK);
    let before = facts(&state);
    let rejected = handler.handle_game_request(
        &mut room,
        1,
        ClientRequest {
            route,
            data: json!({"score":duplicate}),
        },
    );
    assert_response(&rejected, route, WsResponseCode::NO_PERMISSION);
    assert_eq!(facts(&state), before);
    let room = Arc::new(Mutex::new(room));
    let guard = room.lock().await.game_loop_guard("pending").unwrap();
    start_game_loop(
        "pending".into(),
        state.clone(),
        room.clone(),
        Arc::new(Mutex::new(HashMap::new())),
        handler.loop_states.clone(),
        guard,
    );
    wait_until(|| state.lock().unwrap().current_position == 1).await;
    {
        let game = state.lock().unwrap();
        assert_eq!(game.call_history, vec![(0, first)]);
        assert_eq!(game.score, u32::from(first));
        assert!(!game.action_received());
    }
    let next = handler.handle_game_request(
        &mut *room.lock().await,
        2,
        ClientRequest {
            route,
            data: json!({"score":first + 1}),
        },
    );
    assert_response(&next, route, WsResponseCode::OK);
    state.lock().unwrap().request_stop();
    wait_until(|| !handler.loop_states.lock().unwrap().contains_key("pending")).await;
}

#[tokio::test]
async fn pending_play_rejects_an_identical_play() {
    pending_play(vec![3], vec![3]).await;
}
#[tokio::test]
async fn pending_play_rejects_a_different_play() {
    pending_play(vec![3], vec![4]).await;
}
#[tokio::test]
async fn pending_pass_cannot_be_replaced_by_a_play() {
    pending_play(vec![], vec![3]).await;
}
#[tokio::test]
async fn pending_play_cannot_be_replaced_by_a_pass() {
    pending_play(vec![3], vec![]).await;
}
#[tokio::test]
async fn pending_pass_rejects_an_identical_pass() {
    pending_play(vec![], vec![]).await;
}
#[tokio::test]
async fn pending_bid_cannot_raise_twice() {
    pending_bid(1, 2).await;
}
#[tokio::test]
async fn pending_no_bid_cannot_be_replaced_by_a_bid() {
    pending_bid(0, 3).await;
}
#[tokio::test]
async fn pending_bid_cannot_be_replaced_by_no_bid() {
    pending_bid(1, 0).await;
}
#[tokio::test]
async fn pending_no_bid_rejects_an_identical_no_bid() {
    pending_bid(0, 0).await;
}
