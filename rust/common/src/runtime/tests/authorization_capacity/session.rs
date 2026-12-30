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
        self.0.released_rooms.lock().unwrap().push(claim.room_key);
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
