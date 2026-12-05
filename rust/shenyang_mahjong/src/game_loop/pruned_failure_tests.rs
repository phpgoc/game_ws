use super::*;
use crate::game_loop::coverage_tests::loop_room;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use ws_common::{CommonGameState, GameState, SessionSenders};

struct PrunedCommon {
    common: Arc<std::sync::Mutex<CommonGameState>>,
    loops: LoopStateRegistry,
    armed: AtomicBool,
    poison: bool,
    poison_round: Option<std::sync::Weak<std::sync::Mutex<ShenyangMahjongLoopState>>>,
}

impl GameState for PrunedCommon {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<CommonGameState>> {
        if self.armed.swap(false, Ordering::SeqCst) {
            // 固定“已通过睡眠后的停止检查、随后公共状态中毒且索引被清理”的边界。
            // 注入只构造并发清理可留下的状态，不恢复受损牌局。
            if self.poison {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        let _common = self.common.lock().unwrap();
                        panic!("injected common failure after the last stop check");
                    }))
                    .is_err()
                );
            }
            if let Some(state) = self
                .poison_round
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
            {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        let _state = state.lock().unwrap();
                        panic!("injected round failure after the last stop check");
                    }))
                    .is_err()
                );
            }
            self.loops.lock().unwrap().remove("room");
        }
        self.common.clone()
    }
}

async fn pruned_failure_retires_current_room(poison_round: bool) {
    let (service, state, loops) = loop_room(1);
    let common = state.lock().unwrap().base.clone();
    let senders: SessionSenders = Arc::default();
    let (sender, mut received, _disconnected) = ws_common::session_sender_channel(8);
    senders.lock().await.insert(2, sender);
    {
        let mut room = service.lock().await;
        room.set_room_game_state(
            "room",
            Box::new(PrunedCommon {
                common: common.clone(),
                loops: loops.clone(),
                armed: AtomicBool::new(true),
                poison: !poison_round,
                poison_round: poison_round.then(|| Arc::downgrade(&state)),
            }),
        );
        start_game_loop(
            "room".into(),
            state.clone(),
            service.clone(),
            senders.clone(),
            loops.clone(),
            room.game_loop_guard("room").unwrap(),
        );
    }
    let frame = tokio::time::timeout(Duration::from_secs(3), received.recv())
        .await
        .expect("pruned damaged room must be retired rather than left running")
        .unwrap();
    let tokio_tungstenite::tungstenite::Message::Text(frame) = frame else {
        panic!("expected text event");
    };
    let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(value["code"], share_type_public::WsCode::DISBAND as i32);
    let room = service.lock().await;
    assert!(!room.room_exists("room"));
    for session in 1..=4 {
        assert!(room.room_key_of(session).is_none());
    }
    assert_eq!(common.is_poisoned(), !poison_round);
    assert!(state.is_poisoned());
    assert!(!loops.is_poisoned());
    assert!(loops.lock().unwrap().is_empty());
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn pruned_poisoned_common_cannot_silently_end_the_current_mahjong_loop() {
    pruned_failure_retires_current_room(false).await;
}

#[tokio::test]
async fn pruned_poisoned_round_cannot_silently_end_the_current_mahjong_loop() {
    pruned_failure_retires_current_room(true).await;
}

#[tokio::test]
async fn healthy_index_removal_exits_without_modifying_or_retiring_the_room() {
    let (service, state, loops) = loop_room(1);
    let common = state.lock().unwrap().base.clone();
    let before = format!("{:?}", state.lock().unwrap());
    {
        let mut room = service.lock().await;
        room.set_room_game_state(
            "room",
            Box::new(PrunedCommon {
                common: common.clone(),
                loops: loops.clone(),
                armed: AtomicBool::new(true),
                poison: false,
                poison_round: None,
            }),
        );
        start_game_loop(
            "room".into(),
            state.clone(),
            service.clone(),
            Arc::default(),
            loops.clone(),
            room.game_loop_guard("room").unwrap(),
        );
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while Arc::strong_count(&state) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("removed healthy loop must release its state");
    assert_eq!(format!("{:?}", state.lock().unwrap()), before);
    assert!(!common.is_poisoned());
    assert!(!common.lock().unwrap().stop_requested());
    assert!(service.lock().await.room_exists("room"));
    assert!(loops.lock().unwrap().is_empty());
}

struct ReplacedCommon {
    current: Arc<std::sync::Mutex<CommonGameState>>,
    old: Arc<std::sync::Mutex<CommonGameState>>,
    armed: AtomicBool,
}

impl GameState for ReplacedCommon {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<CommonGameState>> {
        if self.armed.swap(false, Ordering::SeqCst) {
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    let _old = self.old.lock().unwrap();
                    panic!("injected stale common failure");
                }))
                .is_err()
            );
        }
        self.current.clone()
    }
}

#[tokio::test]
async fn stale_common_poison_preserves_the_replacement_room_and_registry() {
    let (service, state, loops) = loop_room(1);
    let old = state.lock().unwrap().base.clone();
    let current = service
        .lock()
        .await
        .reset_room_common_state_for_new_game("room")
        .unwrap();
    let replacement = Arc::new(std::sync::Mutex::new(ShenyangMahjongLoopState::new(
        current.clone(),
    )));
    let before = format!("{:?}", replacement.lock().unwrap());
    {
        let mut room = service.lock().await;
        room.set_room_game_state(
            "room",
            Box::new(ReplacedCommon {
                current: current.clone(),
                old: old.clone(),
                armed: AtomicBool::new(true),
            }),
        );
        loops
            .lock()
            .unwrap()
            .insert("room".into(), replacement.clone());
        start_game_loop(
            "room".into(),
            state.clone(),
            service.clone(),
            Arc::default(),
            loops.clone(),
            room.game_loop_guard("room").unwrap(),
        );
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while Arc::strong_count(&state) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old loop must release state without inspecting stale poison");
    assert!(old.is_poisoned());
    assert!(!current.is_poisoned());
    assert!(!current.lock().unwrap().stop_requested());
    assert_eq!(format!("{:?}", replacement.lock().unwrap()), before);
    assert!(Arc::ptr_eq(&loops.lock().unwrap()["room"], &replacement));
    let room = service.lock().await;
    assert!(room.room_exists("room"));
    assert!(Arc::ptr_eq(
        &room.room_common_state("room").unwrap(),
        &current
    ));
}
