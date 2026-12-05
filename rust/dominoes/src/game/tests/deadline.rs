use std::sync::{Arc, Mutex};

use serde_json::json;
use share_type_public::{
    DominoesNoPlayableTiles, DominoesPhase, DominoesRoutes, DominoesRule, GameId, Routes,
    WsResponseCode,
};
use ws_common::{
    ClientRequest, Dispatch, GameHandler, OutboundPayload, RequestResponse, RoomService,
};

use super::DominoesGameHandler;
use crate::{core::DominoesRoundState, game_state::DominoesGameState};

const ROOM: &str = "dominoes-deadline";

#[path = "deadline/websocket.rs"]
mod websocket;

#[derive(Clone, Copy, Debug)]
enum Action {
    SelectStarter,
    Play,
    Draw,
    Pass,
}

fn fixture(
    action: Action,
    count: usize,
) -> (
    RoomService,
    DominoesGameHandler,
    Arc<Mutex<DominoesRoundState>>,
) {
    let mut rooms = RoomService::default();
    let handler = DominoesGameHandler::default();
    for session in 1..=count as u64 {
        rooms.connect(session);
        let joined = rooms
            .handle_common_request(
                session,
                &ClientRequest {
                    route: Routes::JOIN as i32,
                    data: json!({
                        "name": format!("p{session}"), "password": ROOM,
                        "game_id": GameId::DOMINOES as i32,
                    }),
                },
                GameId::DOMINOES,
                || handler.build_room_settings(),
            )
            .unwrap();
        assert_response(
            &joined,
            session,
            Routes::JOIN as i32,
            WsResponseCode::JOINED,
        );
    }
    let round = round_for(&rooms, action);
    let game = DominoesGameState::new(round);
    let state = game.inner.clone();
    rooms.set_room_game_state(ROOM, Box::new(game));
    handler
        .states
        .lock()
        .unwrap()
        .insert(ROOM.into(), state.clone());
    (rooms, handler, state)
}

fn round_for(rooms: &RoomService, action: Action) -> DominoesRoundState {
    let rule = if matches!(action, Action::Draw) {
        DominoesNoPlayableTiles::KeepDrawing
    } else {
        DominoesNoPlayableTiles::PassWithoutDraw
    };
    let mut round = DominoesRoundState::new_with_seed(
        rooms.room_common_state(ROOM).unwrap(),
        DominoesRule::Simple,
        rule,
        35,
        11,
    )
    .unwrap();
    round.start_new_game_pending().unwrap();
    if !matches!(action, Action::SelectStarter) {
        for slot in 0..round.positions.len() {
            round
                .select_starter_slot(round.current_position, slot)
                .unwrap();
        }
        assert_eq!(round.phase, DominoesPhase::Play);
    }
    if matches!(action, Action::Draw | Action::Pass) {
        // Reach a legal draw/pass using the real dealt hands and core moves.
        // No fabricated hand or endpoint may make the negative case vacuous.
        for _ in 0..28 {
            let legal = round.legal_plays(round.current_position);
            let Some(play) = legal.first() else { break };
            round
                .play_tile(round.current_position, play.tile_id, play.endpoint_id)
                .unwrap();
            assert_eq!(round.phase, DominoesPhase::Play);
        }
        let hand = round.hand_state(round.current_position);
        assert!(if matches!(action, Action::Draw) {
            hand.can_draw
        } else {
            hand.can_pass
        });
    }
    round
}

fn request(action: Action, state: &DominoesRoundState) -> ClientRequest {
    let (route, data) = match action {
        Action::SelectStarter => (DominoesRoutes::SELECT_STARTER, json!({"slot_index": 0})),
        Action::Play => {
            let play = state.legal_plays(state.current_position)[0];
            (
                DominoesRoutes::PLAY_TILE,
                json!({"tile_id": play.tile_id, "endpoint_id": play.endpoint_id}),
            )
        }
        Action::Draw => (DominoesRoutes::DRAW_TILE, json!({})),
        Action::Pass => (DominoesRoutes::PASS, json!({})),
    };
    ClientRequest {
        route: route as i32,
        data,
    }
}

fn assert_response(dispatch: &Dispatch, session: u64, route: i32, code: WsResponseCode) {
    assert!(
        dispatch.messages.iter().any(|message| {
            message.recipient == session
                && match &message.payload {
                    OutboundPayload::Response(RequestResponse::WithoutData(reply)) => {
                        reply.route == route && reply.code as i32 == code as i32
                    }
                    OutboundPayload::Response(RequestResponse::WithData(reply)) => {
                        reply.route == route && reply.code as i32 == code as i32
                    }
                    _ => false,
                }
        }),
        "expected {code:?}: {dispatch:?}"
    );
}

fn assert_expired_action(action: Action, count: usize) {
    let (mut rooms, mut handler, state) = fixture(action, count);
    let identity = rooms.room_identity(ROOM).unwrap();
    let (session, pending, before) = {
        let mut round = state.lock().unwrap();
        round.remaining_seconds = 0;
        let session = round.current_position as u64 + 1;
        (session, request(action, &round), format!("{round:?}"))
    };
    let rejected = handler.handle_game_request(&mut rooms, session, pending.clone());
    assert_response(
        &rejected,
        session,
        pending.route,
        WsResponseCode::NO_PERMISSION,
    );
    assert_eq!(
        rejected.messages.len(),
        1,
        "expired {action:?} must not broadcast"
    );
    assert_eq!(
        format!("{:?}", state.lock().unwrap()),
        before,
        "expired {action:?} changed round"
    );
    assert_eq!(rooms.room_identity(ROOM), Some(identity));
    assert!(Arc::ptr_eq(
        &handler.state_for_room(&rooms, ROOM).unwrap(),
        &state
    ));
    // Positive control: the exact same legal request succeeds with one second.
    state.lock().unwrap().remaining_seconds = 1;
    let accepted = handler.handle_game_request(&mut rooms, session, pending.clone());
    assert_response(&accepted, session, pending.route, WsResponseCode::OK);
    assert!(
        accepted
            .messages
            .iter()
            .any(|message| matches!(message.payload, OutboundPayload::Event(_)))
    );
}

#[test]
fn expired_starter_selection_cannot_beat_the_pending_timeout() {
    for count in [3, 4] {
        assert_expired_action(Action::SelectStarter, count);
    }
}

#[test]
fn expired_play_cannot_beat_the_pending_timeout() {
    for count in [3, 4] {
        assert_expired_action(Action::Play, count);
    }
}

#[test]
fn expired_draw_cannot_beat_the_pending_timeout() {
    for count in [3, 4] {
        assert_expired_action(Action::Draw, count);
    }
}

#[test]
fn expired_pass_cannot_beat_the_pending_timeout() {
    for count in [3, 4] {
        assert_expired_action(Action::Pass, count);
    }
}

#[tokio::test]
async fn rejected_expired_actions_still_allow_background_timeout_to_advance() {
    use std::{collections::HashMap, time::Duration};

    for action in [
        Action::SelectStarter,
        Action::Play,
        Action::Draw,
        Action::Pass,
    ] {
        let (mut rooms, mut handler, state) = fixture(action, 3);
        let (position, pending) = {
            let mut round = state.lock().unwrap();
            round.remaining_seconds = 0;
            (round.current_position, request(action, &round))
        };
        let rejected =
            handler.handle_game_request(&mut rooms, position as u64 + 1, pending.clone());
        assert_response(
            &rejected,
            position as u64 + 1,
            pending.route,
            WsResponseCode::NO_PERMISSION,
        );
        let guard = rooms.game_loop_guard(ROOM).unwrap();
        let rooms = Arc::new(tokio::sync::Mutex::new(rooms));
        let (sender, mut messages, _) = ws_common::session_sender_channel(128);
        let senders = Arc::new(tokio::sync::Mutex::new(HashMap::from([(1, sender)])));
        crate::game_loop::start_game_loop(
            ROOM.into(),
            state.clone(),
            rooms.clone(),
            senders,
            handler.states.clone(),
            guard,
        );
        let frame = tokio::time::timeout(Duration::from_secs(2), messages.recv())
            .await
            .unwrap()
            .unwrap();
        let event: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        let (code, source) = match action {
            Action::SelectStarter => (
                share_type_public::DominoesWsCode::STARTER_SELECTED,
                share_type_public::DominoesActionSource::Timeout,
            ),
            Action::Play => (
                share_type_public::DominoesWsCode::PLAY_TILE,
                share_type_public::DominoesActionSource::Timeout,
            ),
            Action::Draw => (
                share_type_public::DominoesWsCode::DRAW_TILE,
                share_type_public::DominoesActionSource::Forced,
            ),
            Action::Pass => (
                share_type_public::DominoesWsCode::PASS,
                share_type_public::DominoesActionSource::Forced,
            ),
        };
        assert_eq!(
            event["code"], code as i32,
            "{action:?}: timeout must keep progressing"
        );
        assert_eq!(event["data"]["source"], source as i32);
        assert_eq!(event["data"]["position"], position);
        state.lock().unwrap().base.lock().unwrap().request_stop();
        tokio::time::timeout(Duration::from_secs(2), async {
            while handler.states.lock().unwrap().contains_key(ROOM) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stopped timeout loop must exit");
    }
}
