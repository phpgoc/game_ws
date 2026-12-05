use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};
use tokio::sync::oneshot;

fn poison<T>(mutex: &std::sync::Mutex<T>) {
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("injected landlord registry cleanup failure");
        }))
        .is_err()
    );
}

#[tokio::test]
async fn removed_poisoned_registry_still_reaches_supervision() {
    for poison_common in [false, true] {
        let (service, state, states) = super::super::coverage_tests::loop_room();
        let identity = LoopIdentity::new("room", &state, &states);
        let common = state.lock().unwrap().base.clone();
        let (sender, mut messages, _) = session_sender_channel(16);
        let senders = Arc::new(Mutex::new(HashMap::from([(1, sender)])));
        let (finished, completion) = oneshot::channel();
        {
            let room = service.lock().await;
            let guard = room.game_loop_guard("room").unwrap();
            let working = service.clone();
            assert!(guard.spawn(service.clone(), senders, async move {
                let room = working.lock().await;
                identity.is_current(&room);
                finished.send(()).ok();
            }));
            if poison_common {
                poison(&common);
            } else {
                poison(&state);
            }
            states.lock().unwrap().remove("room");
        }
        assert!(timeout(DEADLINE, completion).await.unwrap().is_err());
        let room = service.lock().await;
        assert!(!room.room_exists("room"));
        for session in 1..=3 {
            assert!(room.room_key_of(session).is_none());
        }
        assert!(state.is_poisoned());
        assert_eq!(common.is_poisoned(), poison_common);
        assert!(!states.is_poisoned());
        let event: serde_json::Value =
            serde_json::from_str(messages.try_recv().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(event["code"], WsCode::DISBAND as i32);
        assert!(messages.try_recv().is_err());
    }
}

#[tokio::test]
async fn stale_poisoned_state_cannot_touch_the_replacement_room_or_registry() {
    for poison_common in [false, true] {
        let (service, state, states) = super::super::coverage_tests::loop_room();
        let identity = LoopIdentity::new("room", &state, &states);
        let common = state.lock().unwrap().base.clone();
        let replacement_common = service
            .lock()
            .await
            .reset_room_common_state_for_new_game("room")
            .unwrap();
        let replacement = Arc::new(std::sync::Mutex::new(LandlordLoopState::new(
            replacement_common.clone(),
        )));
        let before = facts(&replacement);
        states
            .lock()
            .unwrap()
            .insert("room".into(), replacement.clone());
        if poison_common {
            poison(&common);
        } else {
            poison(&state);
        }
        assert!(!identity.is_live(&service).await);
        identity.cleanup(&service).await;
        assert_eq!(facts(&replacement), before);
        assert!(Arc::ptr_eq(&states.lock().unwrap()["room"], &replacement));
        assert!(Arc::ptr_eq(
            &service.lock().await.room_common_state("room").unwrap(),
            &replacement_common
        ));
        assert_eq!(common.is_poisoned(), poison_common);
        assert_eq!(state.is_poisoned(), !poison_common);
        assert!(!replacement.is_poisoned());
    }
}

#[tokio::test]
async fn replaced_common_removes_only_the_old_poisoned_registry_entry() {
    for poison_common in [false, true] {
        let (service, state, states) = super::super::coverage_tests::loop_room();
        let identity = LoopIdentity::new("room", &state, &states);
        let common = state.lock().unwrap().base.clone();
        let replacement = service
            .lock()
            .await
            .reset_room_common_state_for_new_game("room")
            .unwrap();
        if poison_common {
            poison(&common);
        } else {
            poison(&state);
        }
        identity.cleanup(&service).await;
        assert!(!states.lock().unwrap().contains_key("room"));
        assert!(Arc::ptr_eq(
            &service.lock().await.room_common_state("room").unwrap(),
            &replacement
        ));
        assert_eq!(common.is_poisoned(), poison_common);
        assert_eq!(state.is_poisoned(), !poison_common);
    }
}
