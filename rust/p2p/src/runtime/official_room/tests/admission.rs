use super::*;

#[tokio::test]
async fn reserved_seat_can_reconnect_at_capacity_and_cleanup_admits_a_new_user() {
    let context = test_context().await;
    let (_, session) = test_session(&context, "reconnect").await;
    let (_, other_session) = test_session(&context, "newcomer").await;
    let tasks = Arc::new(ClaimReleaseTasks::with_capacity(1));
    let state = Arc::new(Mutex::new(SignalingState::default()));
    state.lock().await.claims.release_tasks = tasks.clone();
    let (disconnect, _) = watch::channel(false);
    let (sender, _rx) = message_channel(4, MAX_OUTBOUND_BYTES, disconnect);
    let key = test_key();
    let join = |token| {
        authorize(
            &context,
            &state,
            Arc::new(Semaphore::new(1)),
            &key,
            Some(token),
            &sender,
        )
    };
    let Ok((_, seat)) = join(&session).await else {
        panic!("first seat")
    };
    {
        let mut shared = state.lock().await;
        shared.claims.attach(&key, 0, 1, seat);
        shared.claims.disconnect(
            &state,
            1,
            &Membership {
                key: key.clone(),
                position: 0,
            },
        );
    }
    assert!(
        join(&other_session).await.is_err(),
        "away seats still need cleanup capacity"
    );
    let Ok((_, previous)) = join(&session).await else {
        panic!("rejoin must reuse the slot")
    };
    {
        let mut shared = state.lock().await;
        assert!(Arc::ptr_eq(
            &previous,
            &shared.claims.away[&key][0].as_ref().unwrap().reservation
        ));
        shared.claims.attach(&key, 0, 2, previous);
        drop(shared.claims.take(2));
    }
    assert!(
        tasks.reserve().is_none(),
        "detached release returned the slot too early"
    );
    tasks.drain().await;
    let Ok((_, seat)) = join(&other_session).await else {
        panic!("cleanup should free the slot")
    };
    release(seat).await;
    assert!(tasks.reserve().is_some());
    context.close().await;
}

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
