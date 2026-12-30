use super::*;

#[tokio::test]
async fn occupied_room_rejection_does_not_queue_cleanup_or_touch_the_original_seat() {
    let context = test_context().await;
    let (user, session) = test_session(&context, "occupied-test").await;
    let slots = Arc::new(Semaphore::new(1));
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let tasks = state.lock().await.claims.release_tasks.clone();
    let (disconnect, _) = watch::channel(false);
    let (sender, _receiver) = message_channel(4, MAX_OUTBOUND_BYTES, disconnect);
    let key = test_key();
    let Ok((_, seat)) = authorize(
        &context,
        &state,
        slots.clone(),
        &key,
        Some(&session),
        &sender,
    )
    .await
    else {
        panic!("first seat should be granted");
    };
    let other = RoomKey {
        room: "other-room".into(),
        ..key
    };
    let Err(denied) = authorize(&context, &state, slots, &other, Some(&session), &sender).await
    else {
        panic!("the user is already seated");
    };
    let reply: serde_json::Value = serde_json::from_str(denied.message.to_text().unwrap()).unwrap();
    assert_eq!(reply["code"], WsResponseCode::ROOM_OCCUPIED as i32);
    assert!(
        tasks.drain().now_or_never().is_some(),
        "a conflict created a release task"
    );
    assert!(
        run(&context, game_room::owns_user_room(user, &seat.owner))
            .await
            .unwrap()
    );
    release(seat).await;
    context.close().await;
}

#[tokio::test]
async fn session_recheck_shares_join_capacity_and_expires_without_holding_the_room() {
    let context = test_context().await;
    let (_, session) = test_session(&context, "admission-test").await;
    let slots = Arc::new(Semaphore::new(1));
    let state = Arc::new(Mutex::new(SignalingState {
        turn_permission_slots: slots.clone(),
        ..Default::default()
    }));
    let key = test_key();
    let (disconnect, _) = watch::channel(false);
    let (sender, _receiver) = message_channel(64, MAX_OUTBOUND_BYTES, disconnect);
    let Ok((_, claim)) = authorize(
        &context,
        &state,
        slots.clone(),
        &key,
        Some(&session),
        &sender,
    )
    .await
    else {
        panic!("a real session must acquire its room");
    };
    {
        let mut state = state.lock().await;
        let mut room = Room::new();
        room.peers[0] = Some(Peer {
            session_id: 1,
            name: "owner".into(),
            sender,
            turn_allowed: false,
            direct_result: None,
        });
        state.claims.attach(&key, 0, 1, claim);
        state.rooms.insert(key.clone(), room);
        state.memberships.insert(
            1,
            Membership {
                key: key.clone(),
                position: 0,
            },
        );
    }
    assert!(current(&context, &state, 1).await);
    tokio::time::pause();
    let held = slots.acquire().await.unwrap();
    let mut checking = Box::pin(current(&context, &state, 1));
    assert!(
        futures_util::poll!(&mut checking).is_pending(),
        "no room query may bypass an occupied slot"
    );
    assert!(
        state.try_lock().is_ok(),
        "queued check must not block peer departure"
    );
    tokio::time::advance(AUTHORIZATION_TIMEOUT).await;
    drop(held);
    assert!(
        !checking.await,
        "a slot arriving at the deadline cannot grant permission"
    );
    assert_eq!(slots.available_permits(), 1);
    tokio::time::resume();
    assert!(current(&context, &state, 1).await);
    let held = slots.acquire().await.unwrap();
    let mut checking = Box::pin(current(&context, &state, 1));
    assert!(futures_util::poll!(&mut checking).is_pending());
    state.lock().await.rooms.get_mut(&key).unwrap().pairing_id = Some("new-pair".into());
    drop(held);
    assert!(
        !checking.await,
        "a check queued before pairing must not authorize the new pair"
    );
    assert_eq!(slots.available_permits(), 1);
    let claims = std::mem::take(&mut state.lock().await.claims);
    claims.shutdown().await;
    context.close().await;
}
