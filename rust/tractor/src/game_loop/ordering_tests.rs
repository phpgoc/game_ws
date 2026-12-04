use super::coverage_tests::{ROOM_KEY, room_with_players, state_handle};
use super::*;
use share_type_public::TractorRank;
use std::{collections::VecDeque, sync::Mutex as StdMutex};
use ws_common::{CommonGameState, GameState};

struct Running(TractorStateHandle);
impl GameState for Running {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.0.lock().unwrap().base.clone()
    }
}

#[derive(Clone, Copy, Debug)]
enum Case {
    Deal,
    Bury,
    Play,
    NextRound,
    Lobby,
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn ordered(case: Case) {
    let (mut room, common) = room_with_players();
    room.update_room_settings(
        1,
        &share_type_public::WsSettingPayload {
            current_configs: HashMap::from([(KEY_SETTLEMENT_TIME.to_owned(), 1)]),
        },
    )
    .unwrap();
    let phase = match case {
        Case::Deal => TractorPhase::Deal,
        Case::Bury => TractorPhase::Bury,
        Case::Play => TractorPhase::Play,
        _ => TractorPhase::Settlement,
    };
    let state = state_handle(common.clone(), phase);
    {
        let mut game = state.lock().unwrap();
        game.rules.target_rank = TractorRank::THREE;
        game.team_target_ranks = [game.rules.target_rank; 2];
        match case {
            Case::Deal => {
                game.deal_queue = VecDeque::from([(0, 1)]);
                game.total_deal_count = 1;
                game.bottom_cards = vec![53, 54];
                game.hands.insert(0, Vec::new());
            }
            Case::Bury => {
                game.hands.insert(0, vec![1, 2, 3]);
            }
            Case::Play => {
                game.hands =
                    HashMap::from([(0, vec![1]), (1, vec![14]), (2, vec![27]), (3, vec![40])]);
            }
            Case::Lobby => {
                game.team_target_ranks = [TractorRank::A; 2];
            }
            Case::NextRound => {
                game.rules.bottom_card_count = 8;
            }
        }
        game.set_turn_countdown(0);
    }
    room.set_room_game_state(ROOM_KEY, Box::new(Running(state.clone())));
    let room = Arc::new(Mutex::new(room));
    let states: StateRegistry = Arc::new(StdMutex::new(HashMap::from([(
        ROOM_KEY.to_owned(),
        state.clone(),
    )])));
    let (sender, mut messages, _) = ws_common::session_sender_channel(32);
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
    let sending = senders.lock().await;
    let guard = room.lock().await.game_loop_guard(ROOM_KEY).unwrap();
    start_game_loop(
        ROOM_KEY.to_owned(),
        state.clone(),
        room.clone(),
        senders.clone(),
        states.clone(),
        guard,
    );
    wait_until(|| {
        let game = state.lock().unwrap();
        match case {
            Case::Deal => game.dealt_count == 1,
            Case::Bury => game.phase == TractorPhase::Play,
            Case::Play => game.current_trick.len() == 1,
            Case::NextRound => game.round_index == 1,
            Case::Lobby => game.phase == TractorPhase::Start,
        }
    })
    .await;
    let expected = serde_json::to_value(state.lock().unwrap().snapshot()).unwrap();
    assert!(state.try_lock().is_ok());
    let locked = tokio::time::timeout(Duration::from_millis(40), room.lock())
        .await
        .is_err();
    drop(sending);
    let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let frame = messages.recv().await.unwrap();
            let event: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if event["code"] == WsCode::TABLE_SNAPSHOT as i32 {
                break event["data"].clone();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(snapshot, expected, "{case:?}");
    common.lock().unwrap().request_stop();
    wait_until(|| !states.lock().unwrap().contains_key(ROOM_KEY)).await;
    assert!(
        locked,
        "{case:?}: state and outbound messages must commit under one service lock"
    );
}

#[tokio::test]
async fn background_deal_is_ordered() {
    ordered(Case::Deal).await;
}
#[tokio::test]
async fn background_bury_is_ordered() {
    ordered(Case::Bury).await;
}
#[tokio::test]
async fn background_play_is_ordered() {
    ordered(Case::Play).await;
}
#[tokio::test]
async fn background_next_round_is_ordered() {
    ordered(Case::NextRound).await;
}
#[tokio::test]
async fn background_lobby_is_ordered() {
    ordered(Case::Lobby).await;
}
