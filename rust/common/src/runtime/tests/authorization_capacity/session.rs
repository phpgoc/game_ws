use super::*;
use crate::runtime::{
    UserRoomClaim, UserRoomClaimCache, UserRoomClaimFuture, UserRoomClaimOutcome,
};

pub(super) struct Cache(pub(super) Arc<Probe>);

impl UserRoomClaimCache for Cache {
    fn claim(
        &self,
        claim: UserRoomClaim,
        _: String,
        _: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        match claim.room_key.as_str() {
            "room-conflict" => Box::pin(async {
                Ok(UserRoomClaimOutcome::Conflict(crate::WsOccupiedRoom {
                    game: "dominoes".into(),
                    room: "elsewhere".into(),
                }))
            }),
            "room-inactive" => Box::pin(async { Ok(UserRoomClaimOutcome::Inactive) }),
            "room-unknown" => Box::pin(async { anyhow::bail!("response lost") }),
            "room-pending" => {
                self.0
                    .query(claim.game_id, "CLAIM", Ok(UserRoomClaimOutcome::Claimed))
            }
            _ => Box::pin(async { Ok(UserRoomClaimOutcome::Claimed) }),
        }
    }

    fn release(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        let slow = claim.room_key == "room-slow-release";
        self.0.released_rooms.lock().unwrap().push(claim.room_key);
        if slow {
            return self.0.query(claim.game_id, "RELEASE", Ok(true));
        }
        Box::pin(async { Ok(true) })
    }

    fn is_current_session(&self, id: i32, session: String) -> UserRoomClaimFuture<bool> {
        assert_eq!(id, 1);
        assert_eq!(session, "test-session-token");
        self.0.query(GameId::LANDLORD, "SESSION", Ok(true))
    }
}

async fn joined(server: &mut Server) -> Client {
    let mut owner = server.client().await;
    join(&mut owner, GameId::LANDLORD, "owner").await;
    response(&mut owner, Routes::JOIN, WsResponseCode::JOINED).await;
    server.normalized(GameId::LANDLORD, Routes::JOIN).await;
    owner
}

async fn wait_until(test: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn disconnected_departure_still_counts_until_cleanup_returns_its_slot() {
    let mut registry = GameRegistry::new();
    let tasks = Arc::new(crate::runtime::UserRoomClaimTasks::with_capacity(1));
    registry.user_room_claim_tasks = tasks.clone();
    let mut server = Server::start_with_registry(registry, true).await;
    let mut first = begin_departure(&mut server, Routes::QUIT).await;
    first.close(None).await.unwrap();
    let mut next = server.client().await;
    join(&mut next, GameId::DOMINOES, "pending").await;
    // 满额时连缓存占房请求都不能开始。pending 请求一旦被发起将保持挂起。
    response(&mut next, Routes::JOIN, WsResponseCode::NO_PERMISSION).await;
    assert!(server.begun.try_recv().is_err());
    server.probe.release.add_permits(1);
    wait_until(|| tasks.reserve().is_some()).await;
    join(&mut next, GameId::DOMINOES, "replacement").await;
    response(&mut next, Routes::JOIN, WsResponseCode::JOINED).await;
    assert!(tasks.reserve().is_none());
    server.finish().await;
    assert!(tasks.reserve().is_some());
}

#[tokio::test]
async fn quit_disconnect_frees_connection_before_cache_release_finishes() {
    check_pending_release(Routes::QUIT, false).await;
}

#[tokio::test]
async fn connected_quit_waits_for_cache_release_before_acknowledging() {
    let mut server = Server::start_with_session_checks(true).await;
    let mut client = begin_departure(&mut server, Routes::QUIT).await;
    let mut ack = Box::pin(response(&mut client, Routes::QUIT, WsResponseCode::OK));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut ack)
            .await
            .is_err()
    );
    server.probe.release.add_permits(1);
    ack.await;
    server.finish().await;
}

#[tokio::test]
async fn disband_shutdown_frees_connection_and_still_drains_cache_release() {
    check_pending_release(Routes::DISBAND, true).await;
}

async fn begin_departure(server: &mut Server, route: Routes) -> Client {
    let mut client = server.client().await;
    join(&mut client, GameId::LANDLORD, "slow-release").await;
    response(&mut client, Routes::JOIN, WsResponseCode::JOINED).await;
    send(&mut client, route, Value::Null).await;
    server.began((GameId::LANDLORD, "SESSION")).await;
    server.probe.release.add_permits(1);
    server.began((GameId::LANDLORD, "RELEASE")).await;
    assert_eq!(server.stats.room_count().await, 0);
    client
}

async fn check_pending_release(route: Routes, stop: bool) {
    let mut server = Server::start_with_session_checks(true).await;
    let available = server.inbound.available_permits();
    let mut client = begin_departure(&mut server, route).await;
    // 请求已提交，故意阻塞释放缓存，并确认另一条请求已在同一连接排队。
    send(&mut client, Routes::START, Value::String("x".repeat(4096))).await;
    wait_until(|| server.inbound.available_permits() < available - 4096).await;
    if stop {
        server.stop.stop();
    } else {
        client.close(None).await.unwrap();
    }
    let disconnected = tokio::time::timeout(Duration::from_millis(500), async {
        while server.stats.client_count().await != 0
            || server.inbound.available_permits() != available
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let probe = server.probe.clone();
    assert_eq!(probe.active.load(Ordering::SeqCst), 1);
    assert!(
        !server.task.is_finished(),
        "shutdown must drain accepted work"
    );
    probe.release.add_permits(1);
    server.finish().await;
    assert_eq!(*probe.released_rooms.lock().unwrap(), ["room-slow-release"]);
    disconnected.expect("a blocked cache must not retain the socket or queued requests");
}

#[tokio::test]
async fn only_uncertain_or_successful_joins_schedule_a_claim_release() {
    let mut server = Server::start_with_session_checks(true).await;
    let probe = server.probe.clone();
    let mut client = server.client().await;
    for (name, code) in [
        ("conflict", WsResponseCode::ROOM_OCCUPIED),
        ("inactive", WsResponseCode::NO_PERMISSION),
        ("unknown", WsResponseCode::NO_PERMISSION),
    ] {
        join(&mut client, GameId::LANDLORD, name).await;
        response(&mut client, Routes::JOIN, code).await;
    }
    let _owner = joined(&mut server).await;
    join(&mut client, GameId::LANDLORD, "pending").await;
    server.began((GameId::LANDLORD, "CLAIM")).await;
    client.close(None).await.unwrap();
    server.finish().await;
    let mut released = probe.released_rooms.lock().unwrap().clone();
    released.sort();
    assert_eq!(released, ["room-owner", "room-pending", "room-unknown"]);
}

#[tokio::test]
async fn queued_session_check_is_not_constructed_for_a_disconnected_client() {
    let mut server = Server::start_with_session_checks(true).await;
    let mut owner = joined(&mut server).await;
    let mut first = server.client().await;
    join(&mut first, GameId::DOMINOES, "blocked-first").await;
    server.began((GameId::DOMINOES, "JOIN")).await;
    let available = server.inbound.available_permits();
    send(&mut owner, Routes::START, serde_json::json!({})).await;
    wait_until(|| server.inbound.available_permits() < available).await;
    drop(owner);
    wait_until(|| server.inbound.available_permits() == available).await;
    server.assert_one_query_and_unlocked_games();
    server.probe.release.add_permits(1);
    response(&mut first, Routes::JOIN, WsResponseCode::JOINED).await;
    server.finish().await;
}

#[tokio::test]
async fn disconnect_releases_session_request_bytes_before_room_cleanup_can_lock() {
    let mut server = Server::start_with_session_checks(true).await;
    let mut owner = joined(&mut server).await;
    let locked = server.games[0].room_service.lock().await;
    let available = server.inbound.available_permits();
    send(&mut owner, Routes::START, serde_json::json!({})).await;
    wait_until(|| server.inbound.available_permits() < available).await;
    owner.close(None).await.unwrap();
    wait_until(|| server.inbound.available_permits() == available).await;
    assert_eq!(server.probe.calls.load(Ordering::SeqCst), 0);
    drop(locked);
    server.stop.stop();
    let stats = tokio::time::timeout(Duration::from_secs(2), server.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}

#[tokio::test]
async fn disconnect_during_session_check_admits_another_game_before_timeout() {
    let mut server = Server::start_with_session_checks(true).await;
    let mut owner = joined(&mut server).await;
    send(&mut owner, Routes::START, serde_json::json!({})).await;
    server.began((GameId::LANDLORD, "SESSION")).await;
    let mut joiner = server.client().await;
    join(&mut joiner, GameId::DOMINOES, "blocked-next").await;
    server.normalized(GameId::DOMINOES, Routes::JOIN).await;
    server.assert_one_query_and_unlocked_games();
    owner.close(None).await.unwrap();
    server.began((GameId::DOMINOES, "JOIN")).await;
    server.probe.release.add_permits(1);
    response(&mut joiner, Routes::JOIN, WsResponseCode::JOINED).await;
    assert_eq!(server.probe.calls.load(Ordering::SeqCst), 2);
    server.finish().await;
}

#[tokio::test]
async fn stop_cancels_session_check_and_releases_its_inbound_bytes() {
    let mut server = Server::start_with_session_checks(true).await;
    let mut owner = joined(&mut server).await;
    let budget = server.inbound.clone();
    let available = budget.available_permits();
    send(&mut owner, Routes::START, serde_json::json!({})).await;
    server.began((GameId::LANDLORD, "SESSION")).await;
    assert!(budget.available_permits() < available);
    server.finish().await;
    assert_eq!(budget.available_permits(), available);
}
