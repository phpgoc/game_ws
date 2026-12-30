use super::*;

#[tokio::test]
async fn session_recheck_shares_join_capacity_and_expires_without_holding_the_room() {
    let context = test_context().await;
    let session = context
        .scope(async {
            let user = data::service::user::create(data::input::UserCreateInput {
                name: "owner".into(),
                account: "admission-test".into(),
                email: None,
                third_platform: 2,
                avatar_url: "https://example.com/owner.png".into(),
                share_id: 0,
            })
            .await
            .unwrap();
            data::service::cache::set_session(user.id).await.unwrap()
        })
        .await
        .unwrap();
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
