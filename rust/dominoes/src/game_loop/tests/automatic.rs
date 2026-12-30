use std::collections::HashMap;

use share_type_public::{DominoesWsCode, GameId, Routes, WsRequest};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};
use tokio_tungstenite::tungstenite::Message;
use ws_common::{GameSettings, OutboundPayload, SessionId, session_sender_channel};

use super::*;
use crate::game_state::DominoesGameState;

const ROOM: &str = "dominoes-decision";
const DEADLINE: Duration = Duration::from_secs(3);

#[tokio::test]
async fn human_timeout_announces_the_correct_policy_before_the_play() {
    for member in [false, true] {
        let (game, mut receiver) = table();
        let (position, expected, countdown) = {
            let mut state = game.state.lock().unwrap();
            let position = state.current_position;
            let mut common = game.common.lock().unwrap();
            common.clear_away_position(position);
            common.set_member_position(position, member);
            drop(common);
            state.remaining_seconds = 1;
            let legal = state.legal_plays(position);
            (
                position,
                legal[usize::from(member)],
                Countdown::current(&state),
            )
        };
        let step = game
            .advance(
                Some(countdown),
                Arc::new(Semaphore::new(1)),
                |_, _, legal| legal[1],
            )
            .await;
        assert!(matches!(step, LoopStep::Again));
        let away = event(receiver.try_recv().unwrap());
        assert_eq!(away["code"], share_type_public::WsCode::AWAY as i32);
        assert_eq!(away["data"]["position"], position);
        assert_eq!(away["data"]["is_ai_takeover"], member);
        let play = event(receiver.try_recv().unwrap());
        assert_eq!(play["code"], DominoesWsCode::PLAY_TILE as i32);
        let source = if member {
            DominoesActionSource::AiTakeover
        } else {
            DominoesActionSource::Timeout
        };
        assert_eq!(play["data"]["source"], source as i32);
        assert_eq!(play["data"]["placement"]["tile"]["id"], expected.tile_id);
        let common = game.common.lock().unwrap();
        assert!(common.is_away(position));
        assert_eq!(common.is_ai_takeover_position(position), member);
    }
}

#[tokio::test]
async fn other_seat_control_changes_do_not_cancel_the_current_choice() {
    let (game, mut receiver) = table();
    let (release, task, selected) = blocked_choice(game.clone(), Arc::new(Semaphore::new(1))).await;
    {
        let _room = game.service.lock().await;
        let state = game.state.lock().unwrap();
        let other = (state.current_position + 1) % state.positions.len();
        let mut common = game.common.lock().unwrap();
        common.mark_away(other);
        common.mark_ai_takeover_position(other);
        common.clear_away_position(other);
    }
    release.send(()).unwrap();
    assert!(matches!(
        timeout(DEADLINE, task).await.unwrap().unwrap(),
        LoopStep::Again
    ));
    assert_eq!(game.state.lock().unwrap().placements.len(), 1);
    let play = event(receiver.try_recv().unwrap());
    assert_eq!(play["code"], DominoesWsCode::PLAY_TILE as i32);
    assert_eq!(play["data"]["placement"]["tile"]["id"], selected.tile_id);
}

fn settings() -> ws_common::SettingsBuilderResult {
    (GameSettings::new(3, 4), HashMap::new())
}

fn join(room: &mut RoomService, session: SessionId, key: &str) {
    room.handle_common_request(
        session,
        &WsRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({
                "name": format!("P{session}"),
                "password": key,
                "game_id": GameId::DOMINOES as i32,
            }),
        },
        GameId::DOMINOES,
        settings,
    )
    .expect("join handled");
    assert_eq!(room.room_key_of(session).as_deref(), Some(key));
}

pub(super) fn table() -> (Arc<GameLoop>, tokio::sync::mpsc::Receiver<Message>) {
    let mut room = RoomService::default();
    for session in 1..=3 {
        join(&mut room, session, ROOM);
    }
    let common = room.room_common_state(ROOM).unwrap();
    let mut round = DominoesRoundState::new_with_seed(
        Arc::clone(&common),
        DominoesRule::Simple,
        DominoesNoPlayableTiles::PassWithoutDraw,
        35,
        11,
    )
    .unwrap();
    round.start_new_game().unwrap();
    round.remaining_seconds = 0;
    assert!(round.legal_plays(round.current_position).len() > 1);
    {
        let mut common = common.lock().unwrap();
        common.set_member_position(round.current_position, true);
        common.mark_away(round.current_position);
        common.mark_ai_takeover_position(round.current_position);
    }
    let state = DominoesGameState::new(round);
    let inner = Arc::clone(&state.inner);
    room.set_room_game_state(ROOM, Box::new(state));
    let (sender, receiver, _) = session_sender_channel(32);
    (
        Arc::new(GameLoop {
            key: ROOM.to_owned(),
            states: Arc::new(Mutex::new(HashMap::from([(
                ROOM.to_owned(),
                Arc::clone(&inner),
            )]))),
            state: inner,
            service: Arc::new(AsyncMutex::new(room)),
            senders: Arc::new(AsyncMutex::new(HashMap::from([(1, sender)]))),
            common,
        }),
        receiver,
    )
}

pub(super) async fn blocked_choice(
    game: Arc<GameLoop>,
    slots: Arc<Semaphore>,
) -> (
    oneshot::Sender<()>,
    JoinHandle<LoopStep>,
    WsDominoesLegalPlay,
) {
    let (started, wait_started) = oneshot::channel();
    let (release, wait_release) = oneshot::channel();
    let task = tokio::spawn(async move {
        game.advance(None, slots, move |_, _, legal| {
            let play = *legal.last().unwrap();
            started.send(play).unwrap();
            wait_release.blocking_recv().unwrap();
            play
        })
        .await
    });
    let play = timeout(DEADLINE, wait_started).await.unwrap().unwrap();
    (release, task, play)
}

fn event(frame: Message) -> serde_json::Value {
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_ai_allows_requests_in_other_rooms_and_then_queues_its_play_in_order() {
    let (game, mut receiver) = table();
    let (release, task, selected) =
        blocked_choice(Arc::clone(&game), Arc::new(Semaphore::new(1))).await;
    let live_locks_released = timeout(Duration::from_secs(1), async {
        let mut room = game.service.lock().await;
        assert!(game.state.try_lock().is_ok() && game.common.try_lock().is_ok());
        join(&mut room, 4, "another-dominoes-room");
    })
    .await
    .is_ok();
    let queue = game.senders.lock().await;
    release.send(()).unwrap();
    assert!(live_locks_released);
    timeout(DEADLINE, async {
        while game.state.lock().unwrap().placements.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(game.service.try_lock().is_err());
    assert!(receiver.try_recv().is_err());
    drop(queue);
    assert!(matches!(task.await.unwrap(), LoopStep::Again));
    let play = event(receiver.try_recv().unwrap());
    assert_eq!(play["code"], DominoesWsCode::PLAY_TILE as i32);
    assert_eq!(
        play["data"]["source"],
        DominoesActionSource::AiTakeover as i32
    );
    assert_eq!(play["data"]["placement"]["tile"]["id"], selected.tile_id);
    assert_eq!(
        event(receiver.try_recv().unwrap())["code"],
        DominoesWsCode::TABLE_SNAPSHOT as i32
    );
}

#[tokio::test]
async fn returned_player_discards_the_old_choice_and_keeps_the_worker_limit() {
    let (game, mut receiver) = table();
    let slots = Arc::new(Semaphore::new(1));
    let (release, task, _) = blocked_choice(Arc::clone(&game), Arc::clone(&slots)).await;
    let (position, revision) = {
        let state = game.state.lock().unwrap();
        (state.current_position, state.turn_revision)
    };
    {
        let mut room = timeout(DEADLINE, game.service.lock()).await.unwrap();
        let session = game.common.lock().unwrap().players[&position].0;
        let dispatch = room
            .handle_common_request(
                session,
                &WsRequest {
                    route: Routes::BACK as i32,
                    data: serde_json::Value::Null,
                },
                GameId::DOMINOES,
                settings,
            )
            .expect("BACK handled");
        assert!(dispatch.messages.iter().any(|message| {
            matches!(&message.payload, OutboundPayload::Event(event) if event.code == share_type_public::WsCode::BACK as i32)
        }));
    }
    assert!(matches!(
        timeout(DEADLINE, task).await.unwrap().unwrap(),
        LoopStep::Again
    ));
    assert_eq!(slots.available_permits(), 0);
    release.send(()).unwrap();
    let _permit = timeout(DEADLINE, slots.acquire()).await.unwrap().unwrap();
    let state = game.state.lock().unwrap();
    assert!(state.placements.is_empty());
    assert_eq!(state.current_position, position);
    assert_ne!(state.turn_revision, revision);
    assert_eq!(state.remaining_seconds, 30);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn abandoned_ai_choice_does_not_reach_the_replaced_room() {
    let (game, mut receiver) = table();
    let (release, task, _) = blocked_choice(Arc::clone(&game), Arc::new(Semaphore::new(1))).await;
    let replacement = timeout(DEADLINE, game.service.lock())
        .await
        .unwrap()
        .reset_room_common_state_for_new_game(ROOM)
        .unwrap();
    release.send(()).unwrap();
    assert!(matches!(
        timeout(DEADLINE, task).await.unwrap().unwrap(),
        LoopStep::Again | LoopStep::Stop
    ));
    assert!(game.state.lock().unwrap().placements.is_empty());
    assert!(receiver.try_recv().is_err());
    let installed = game.service.lock().await.room_common_state(ROOM).unwrap();
    assert!(Arc::ptr_eq(&replacement, &installed));
}

#[tokio::test]
async fn panicking_or_invalid_ai_uses_the_first_legal_play() {
    for panic_in_worker in [false, true] {
        let (game, mut receiver) = table();
        let first = {
            let state = game.state.lock().unwrap();
            state.legal_plays(state.current_position)[0]
        };
        let step = game
            .advance(None, Arc::new(Semaphore::new(1)), move |_, _, _| {
                assert!(!panic_in_worker, "test dominoes AI failure");
                WsDominoesLegalPlay {
                    tile_id: -1,
                    endpoint_id: None,
                    score: 0,
                }
            })
            .await;
        assert!(matches!(step, LoopStep::Again));
        let play = event(receiver.try_recv().unwrap());
        assert_eq!(play["code"], DominoesWsCode::PLAY_TILE as i32);
        assert_eq!(play["data"]["placement"]["tile"]["id"], first.tile_id);
        assert_eq!(game.state.lock().unwrap().placements.len(), 1);
    }
}

#[tokio::test]
async fn slow_choice_falls_back_and_cannot_apply_after_the_turn_advances() {
    let (game, mut receiver) = table();
    let first = {
        let state = game.state.lock().unwrap();
        state.legal_plays(state.current_position)[0]
    };
    let slots = Arc::new(Semaphore::new(1));
    let (release, task, late) = blocked_choice(game.clone(), slots.clone()).await;
    assert_ne!(late, first);
    assert!(matches!(
        timeout(Duration::from_secs(4), task)
            .await
            .unwrap()
            .unwrap(),
        LoopStep::Again
    ));
    assert_eq!(slots.available_permits(), 0);
    let play = event(receiver.try_recv().unwrap());
    assert_eq!(play["code"], DominoesWsCode::PLAY_TILE as i32);
    assert_eq!(play["data"]["placement"]["tile"]["id"], first.tile_id);
    release.send(()).unwrap();
    let _permit = timeout(DEADLINE, slots.acquire()).await.unwrap().unwrap();
    assert_eq!(game.state.lock().unwrap().placements.len(), 1);
}

#[tokio::test]
async fn pause_round_trip_discards_in_flight_choice() {
    let (game, mut receiver) = table();
    let slots = Arc::new(Semaphore::new(1));
    let (release, task, _) = blocked_choice(game.clone(), slots.clone()).await;
    let before = game.state.lock().unwrap().table_snapshot();
    {
        let mut room = timeout(DEADLINE, game.service.lock()).await.unwrap();
        for route in [Routes::PAUSE, Routes::RESUME] {
            room.handle_common_request(
                1,
                &WsRequest {
                    route: route as i32,
                    data: serde_json::Value::Null,
                },
                GameId::DOMINOES,
                settings,
            )
            .unwrap();
            assert_eq!(
                game.common.lock().unwrap().paused,
                matches!(route, Routes::PAUSE)
            );
        }
    }
    // Cancellation must release the foreground before the calculation deadline,
    // while the still-running worker continues to hold its concurrency permit.
    let step = timeout(Duration::from_secs(1), task).await;
    let permits_before_release = slots.available_permits();
    release.send(()).unwrap();
    let permit = timeout(DEADLINE, slots.acquire()).await.unwrap().unwrap();
    assert!(matches!(step.unwrap().unwrap(), LoopStep::Again));
    assert_eq!(permits_before_release, 0);
    assert_eq!(
        serde_json::to_value(game.state.lock().unwrap().table_snapshot()).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert!(receiver.try_recv().is_err());
    drop(permit);
    game.advance(None, slots, |_, _, legal| legal[0]).await;
    assert_eq!(game.state.lock().unwrap().placements.len(), 1);
    assert_eq!(
        event(receiver.try_recv().unwrap())["code"],
        DominoesWsCode::PLAY_TILE as i32
    );
    assert_eq!(
        event(receiver.try_recv().unwrap())["code"],
        DominoesWsCode::TABLE_SNAPSHOT as i32
    );
    while let Ok(frame) = receiver.try_recv() {
        assert_ne!(event(frame)["code"], DominoesWsCode::PLAY_TILE as i32);
    }
}
