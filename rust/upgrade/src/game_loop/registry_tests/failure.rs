use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

fn poison<T>(mutex: &std::sync::Mutex<T>) {
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("injected registry cleanup race");
        }))
        .is_err()
    );
}

#[tokio::test]
async fn removed_poisoned_registry_still_reaches_supervision() {
    for poison_common in [false, true] {
        let table = running(UpgradePhase::Play);
        let key = table.key.clone();
        let service = table.service.clone();
        let senders = table.senders.clone();
        let states = table.states.clone();
        let state = table.state.clone();
        let common = table.common.clone();
        let (sender, mut messages, _) = ws_common::session_sender_channel(8);
        senders.lock().await.insert(1, sender);
        let (finished, completion) = oneshot::channel();
        {
            let room = service.lock().await;
            let guard = room.game_loop_guard(&key).unwrap();
            assert!(guard.spawn(service.clone(), senders.clone(), async move {
                table.run().await;
                finished.send(()).ok();
            }));
            if poison_common {
                poison(&common);
            } else {
                poison(&state);
            }
            states.lock().unwrap().remove(&key);
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(2), completion)
                .await
                .unwrap()
                .is_err()
        );
        let room = service.lock().await;
        assert!(!room.room_exists(&key));
        for session in 1..=4 {
            assert!(room.room_key_of(session).is_none());
        }
        assert!(state.is_poisoned());
        assert_eq!(common.is_poisoned(), poison_common);
        assert!(!states.is_poisoned());
        let message = messages
            .try_recv()
            .expect("failed room must receive disband");
        let event: serde_json::Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        assert_eq!(event["code"], WsCode::DISBAND as i32);
        assert!(messages.try_recv().is_err());
    }
}

#[tokio::test]
async fn stale_poisoned_state_does_not_touch_replacement_room_or_index() {
    for poison_common in [false, true] {
        let table = running(UpgradePhase::Play);
        let service = table.service.clone();
        let key = table.key.clone();
        let states = table.states.clone();
        let old_common = table.common.clone();
        let old_state = table.state.clone();
        let common = service
            .lock()
            .await
            .reset_room_common_state_for_new_game(&key)
            .unwrap();
        let replacement =
            super::super::super::coverage_tests::state_handle(common.clone(), UpgradePhase::Play);
        let before = serde_json::to_value(replacement.lock().unwrap().snapshot()).unwrap();
        states
            .lock()
            .unwrap()
            .insert(key.clone(), replacement.clone());
        if poison_common {
            poison(&old_common);
        } else {
            poison(&old_state);
        }
        tokio::time::timeout(Duration::from_millis(100), table.run())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            &service.lock().await.room_common_state(&key).unwrap(),
            &common
        ));
        assert!(Arc::ptr_eq(&states.lock().unwrap()[&key], &replacement));
        assert_eq!(
            serde_json::to_value(replacement.lock().unwrap().snapshot()).unwrap(),
            before
        );
        assert_eq!(old_common.is_poisoned(), poison_common);
        assert_eq!(old_state.is_poisoned(), !poison_common);
        assert!(!replacement.is_poisoned());
    }
}
