use super::*;

#[tokio::test]
#[ignore = "requires isolated DATA_TEST_REDIS_URL"]
async fn redis_recovers_timed_out_departures_without_removing_a_replacement() {
    let context = DataContext::connect(&data::config::DataConfig {
        database_url: "sqlite::memory:".into(),
        max_connections: 1,
        cache_type: data::config::CacheType::Redis,
        redis_url: std::env::var("DATA_TEST_REDIS_URL").unwrap(),
        ..Default::default()
    })
    .await
    .unwrap();
    let state = Arc::new(Mutex::new(SignalingState::default()));
    let tasks = state.lock().await.claims.release_tasks.clone();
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
    let (first, first_session) = test_session(&context, "first").await;
    let (second, second_session) = test_session(&context, "second").await;
    let Ok((_, a)) = join(&first_session).await else {
        panic!("first seat")
    };
    let Ok((_, b)) = join(&second_session).await else {
        panic!("second seat")
    };
    let a_owner = a.owner.clone();
    let b_owner = b.owner.clone();

    // 只推进排队期限，真实 Redis 读写都在正常时钟下执行。
    tokio::time::pause();
    let gate = Semaphore::new(0);
    let mut full = Box::pin(occupy_release_slots(&tasks, &gate));
    assert!(futures_util::poll!(&mut full).is_pending());
    let mut leaving = Box::pin(futures_util::future::join(release(a), release(b)));
    assert!(futures_util::poll!(&mut leaving).is_pending());
    leaving.await;
    tokio::time::resume();
    assert!(
        run(&context, game_room::owns_user_room(first, &a_owner))
            .await
            .unwrap()
    );
    let room = WsOccupiedRoom {
        game: key.game.clone(),
        room: key.room.clone(),
    };
    assert_eq!(
        run(
            &context,
            game_room::claim_user_room(
                second,
                &second_session,
                &room,
                "replacement",
                Some(&b_owner)
            )
        )
        .await
        .unwrap(),
        UserRoomClaimResult::Claimed
    );
    drop(full);
    tokio::time::timeout(Duration::from_secs(5), tasks.drain())
        .await
        .unwrap();
    let Ok((_, rejoined)) = join(&first_session).await else {
        panic!("old claim blocked rejoin")
    };
    assert!(
        run(&context, game_room::owns_user_room(second, "replacement"))
            .await
            .unwrap()
    );
    release(rejoined).await;
    assert!(
        run(
            &context,
            game_room::release_user_room(second, "replacement")
        )
        .await
        .unwrap()
    );
    context.close().await;
}
