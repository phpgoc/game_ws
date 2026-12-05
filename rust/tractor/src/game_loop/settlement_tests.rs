use super::super::coverage_tests::{ROOM_KEY, room_with_players, state_handle};
use super::*;
use std::sync::Mutex as StdMutex;
use ws_common::{CommonGameState, GameState};

struct Running(TractorStateHandle);

impl GameState for Running {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.0.lock().unwrap().base.clone()
    }
}

fn settling() -> Loop {
    running(TractorPhase::Settlement)
}

pub(super) fn running(phase: TractorPhase) -> Loop {
    let (mut room, common) = room_with_players();
    let state = state_handle(common.clone(), phase);
    {
        let mut game = state.lock().unwrap();
        game.rules.target_rank = share_type_public::TractorRank::THREE;
        game.team_target_ranks = [game.rules.target_rank; 2];
    }
    room.set_room_game_state(ROOM_KEY, Box::new(Running(state.clone())));
    Loop {
        key: ROOM_KEY.to_owned(),
        states: Arc::new(StdMutex::new(HashMap::from([(
            ROOM_KEY.to_owned(),
            state.clone(),
        )]))),
        state,
        service: Arc::new(Mutex::new(room)),
        senders: Arc::new(Mutex::new(HashMap::new())),
        common,
        configs: HashMap::new(),
    }
}

fn snapshot(loop_state: &Loop) -> serde_json::Value {
    serde_json::to_value(loop_state.state.lock().unwrap().snapshot()).unwrap()
}

#[tokio::test]
async fn paused_settlement_is_preserved_and_resumes_once() {
    let loop_state = settling();
    assert!(matches!(
        loop_state
            .step(automatic::Turn::capture(&loop_state.state))
            .await,
        Step::Settle(_)
    ));
    {
        let _room = loop_state.service.lock().await;
        loop_state.common.lock().unwrap().paused = true;
    }
    let before = snapshot(&loop_state);
    assert_eq!(
        loop_state.finish_settlement().await,
        Some(Duration::from_secs(1))
    );
    assert_eq!(snapshot(&loop_state), before);
    {
        let _room = loop_state.service.lock().await;
        loop_state.common.lock().unwrap().paused = false;
    }
    assert!(loop_state.finish_settlement().await.is_some());
    assert_eq!(loop_state.state.lock().unwrap().round_index, 1);
    assert_eq!(loop_state.state.lock().unwrap().phase, TractorPhase::Deal);
    let advanced = snapshot(&loop_state);
    assert_eq!(loop_state.finish_settlement().await, Some(Duration::ZERO));
    assert_eq!(snapshot(&loop_state), advanced);
}

#[tokio::test]
async fn stopped_settlement_does_not_advance() {
    let loop_state = settling();
    assert!(matches!(
        loop_state
            .step(automatic::Turn::capture(&loop_state.state))
            .await,
        Step::Settle(_)
    ));
    {
        let _room = loop_state.service.lock().await;
        loop_state.common.lock().unwrap().request_stop();
    }
    let before = snapshot(&loop_state);
    assert_eq!(loop_state.finish_settlement().await, None);
    assert_eq!(snapshot(&loop_state), before);
}

#[tokio::test]
async fn manual_next_round_is_not_advanced_again() {
    let loop_state = settling();
    assert!(matches!(
        loop_state
            .step(automatic::Turn::capture(&loop_state.state))
            .await,
        Step::Settle(_)
    ));
    {
        let _room = loop_state.service.lock().await;
        assert!(
            loop_state
                .state
                .lock()
                .unwrap()
                .advance_after_settlement()
                .unwrap()
        );
    }
    let before = snapshot(&loop_state);
    assert_eq!(loop_state.finish_settlement().await, Some(Duration::ZERO));
    assert_eq!(snapshot(&loop_state), before);
}

#[tokio::test]
async fn replaced_match_preserves_old_state_and_new_registration() {
    let loop_state = settling();
    assert!(matches!(
        loop_state
            .step(automatic::Turn::capture(&loop_state.state))
            .await,
        Step::Settle(_)
    ));
    let (new_common, new_state) = {
        let mut room = loop_state.service.lock().await;
        let common = room.reset_room_common_state_for_new_game(ROOM_KEY).unwrap();
        let state = state_handle(common.clone(), TractorPhase::Deal);
        room.set_room_game_state(ROOM_KEY, Box::new(Running(state.clone())));
        loop_state
            .states
            .lock()
            .unwrap()
            .insert(ROOM_KEY.to_owned(), state.clone());
        (common, state)
    };
    let before = snapshot(&loop_state);
    assert_eq!(loop_state.finish_settlement().await, None);
    assert_eq!(snapshot(&loop_state), before);
    let old_state = loop_state.state.clone();
    let states = loop_state.states.clone();
    let room = loop_state.service.clone();
    loop_state.run().await;
    assert_eq!(
        serde_json::to_value(old_state.lock().unwrap().snapshot()).unwrap(),
        before
    );
    assert!(Arc::ptr_eq(&states.lock().unwrap()[ROOM_KEY], &new_state));
    assert!(Arc::ptr_eq(
        &room.lock().await.room_common_state(ROOM_KEY).unwrap(),
        &new_common
    ));
}
