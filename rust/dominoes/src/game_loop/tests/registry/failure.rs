use super::*;
use share_type_public::WsCode;
use std::panic::{AssertUnwindSafe, catch_unwind};
use tokio::sync::oneshot;

fn poison<T>(mutex: &Mutex<T>) {
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("injected dominoes registry cleanup race");
        }))
        .is_err()
    );
}

#[tokio::test]
async fn removed_poisoned_registry_still_reaches_supervision() {
    for poison_common in [false, true] {
        let (game, mut messages) = super::super::automatic::table();
        let (finished, completion) = oneshot::channel();
        {
            let room = game.service.lock().await;
            let guard = room.game_loop_guard(&game.key).unwrap();
            let working = game.clone();
            assert!(
                guard.spawn(game.service.clone(), game.senders.clone(), async move {
                    working
                        .advance(None, Arc::new(Semaphore::new(1)), |_, _, legal| legal[0])
                        .await;
                    finished.send(()).ok();
                })
            );
            if poison_common {
                poison(&game.common);
            } else {
                poison(&game.state);
            }
            game.states.lock().unwrap().remove(&game.key);
        }
        assert!(timeout(DEADLINE, completion).await.unwrap().is_err());
        let room = game.service.lock().await;
        assert!(!room.room_exists(&game.key));
        for session in 1..=3 {
            assert!(room.room_key_of(session).is_none());
        }
        assert!(game.state.is_poisoned());
        assert_eq!(game.common.is_poisoned(), poison_common);
        assert!(!game.states.is_poisoned());
        let event: serde_json::Value =
            serde_json::from_str(messages.try_recv().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(event["code"], WsCode::DISBAND as i32);
        assert!(messages.try_recv().is_err());
    }
}

#[tokio::test]
async fn stale_poisoned_state_cannot_touch_the_replacement_room_or_registry() {
    for poison_common in [false, true] {
        let (game, mut messages) = super::super::automatic::table();
        let common = game
            .service
            .lock()
            .await
            .reset_room_common_state_for_new_game(&game.key)
            .unwrap();
        let mut state = game.state.lock().unwrap().clone();
        state.base = common.clone();
        let replacement = Arc::new(Mutex::new(state));
        let before = serde_json::to_value(replacement.lock().unwrap().table_snapshot()).unwrap();
        game.states
            .lock()
            .unwrap()
            .insert(game.key.clone(), replacement.clone());
        if poison_common {
            poison(&game.common);
        } else {
            poison(&game.state);
        }
        let step = game
            .advance(None, Arc::new(Semaphore::new(1)), |_, _, legal| legal[0])
            .await;
        assert!(matches!(step, LoopStep::Stop));
        game.cleanup().await;
        assert_eq!(
            serde_json::to_value(replacement.lock().unwrap().table_snapshot()).unwrap(),
            before
        );
        assert!(Arc::ptr_eq(
            &game.states.lock().unwrap()[&game.key],
            &replacement
        ));
        assert!(Arc::ptr_eq(
            &game
                .service
                .lock()
                .await
                .room_common_state(&game.key)
                .unwrap(),
            &common
        ));
        assert_eq!(game.common.is_poisoned(), poison_common);
        assert_eq!(game.state.is_poisoned(), !poison_common);
        assert!(!replacement.is_poisoned());
        assert!(messages.try_recv().is_err());
    }
}

#[tokio::test]
async fn replaced_common_removes_old_poisoned_registry_without_reading_it() {
    for poison_common in [false, true] {
        let (game, mut messages) = super::super::automatic::table();
        let common = game
            .service
            .lock()
            .await
            .reset_room_common_state_for_new_game(&game.key)
            .unwrap();
        if poison_common {
            poison(&game.common);
        } else {
            poison(&game.state);
        }
        game.cleanup().await;
        assert!(!game.states.lock().unwrap().contains_key(&game.key));
        assert!(Arc::ptr_eq(
            &game
                .service
                .lock()
                .await
                .room_common_state(&game.key)
                .unwrap(),
            &common
        ));
        assert_eq!(game.common.is_poisoned(), poison_common);
        assert_eq!(game.state.is_poisoned(), !poison_common);
        assert!(messages.try_recv().is_err());
    }
}
