use super::*;
use crate::runtime::{GameRegistry, lifecycle::close_games};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

struct Gate {
    started: mpsc::UnboundedSender<i32>,
    finish: Arc<Semaphore>,
    inject_failures: bool,
    retry: AtomicBool,
}

impl UserRoomClaimCache for Gate {
    fn claim(
        &self,
        _: UserRoomClaim,
        _: String,
        _: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        unreachable!()
    }

    fn release(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        self.started.send(claim.user_id).unwrap();
        if self.inject_failures {
            match claim.user_id {
                1 => panic!("failed to create the release future"),
                2 => return Box::pin(async { panic!("release poll failed") }),
                3 if !self.retry.swap(true, Ordering::Relaxed) => {
                    return Box::pin(async { anyhow::bail!("transient cache failure") });
                }
                4 => return Box::pin(async { Ok(false) }),
                _ => {}
            }
        }
        let finish = self.finish.clone();
        Box::pin(async move {
            finish.acquire().await.unwrap().forget();
            Ok(true)
        })
    }

    fn is_current_session(&self, _: i32, _: String) -> UserRoomClaimFuture<bool> {
        unreachable!()
    }
}

async fn rooms(
    count: i32,
    inject_failures: bool,
) -> (GameRegistry, mpsc::UnboundedReceiver<i32>, Arc<Semaphore>) {
    let (started, events) = mpsc::unbounded_channel();
    let finish = Arc::new(Semaphore::new(0));
    let cache = Arc::new(Gate {
        started,
        finish: finish.clone(),
        inject_failures,
        retry: AtomicBool::new(false),
    });
    let mut registry = GameRegistry::new();
    registry.register(super::super::DefaultHookHandler).unwrap();
    let mut room = registry.slots[0].room_service.lock().await;
    for user_id in 1..=count {
        let key = format!("table-{user_id}");
        room.handle_common_request(
            user_id as _,
            &crate::ClientRequest {
                route: share_type_public::Routes::JOIN as i32,
                data: serde_json::json!({
                    "name": "owner", "password": key, "game_id": GameId::LANDLORD as i32,
                }),
            },
            GameId::LANDLORD,
            || (crate::GameSettings::new(1, 4), Default::default()),
        )
        .unwrap();
        assert!(room.room_exists(&key));
        room.attach_claim(Arc::new(
            UserRoomClaimReservation::try_new(
                cache.clone(),
                registry.user_room_claim_tasks.clone(),
                UserRoomClaim {
                    user_id,
                    game_id: GameId::LANDLORD,
                    room_key: key,
                    owner: format!("owner-{user_id}"),
                },
            )
            .unwrap(),
        ));
    }
    drop(room);
    (registry, events, finish)
}

#[tokio::test(start_paused = true)]
async fn slow_room_does_not_serialize_or_flood_the_cache_during_shutdown() {
    let (registry, mut events, finish) = rooms(41, false).await;
    let mut shutdown = Box::pin(close_games(&registry));
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    assert!(registry.slots[0].room_service.try_lock().is_ok());
    assert_eq!(events.len(), 16, "limit the first batch of cache requests");
    finish.add_permits(1);
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    assert_eq!(
        events.len(),
        17,
        "refill one free slot without waiting for the batch"
    );
    finish.add_permits(40);
    shutdown.await.unwrap();
    let mut released = Vec::new();
    while let Some(id) = events.recv().await {
        released.push(id);
    }
    released.sort_unstable();
    assert_eq!(released, (1..=41).collect::<Vec<_>>());
}

#[tokio::test(start_paused = true)]
async fn stuck_cache_does_not_restart_the_shutdown_timeout_for_queued_rooms_or_drop() {
    let (registry, events, finish) = rooms(41, false).await;
    tokio::time::timeout(Duration::from_secs(11), close_games(&registry))
        .await
        .expect("all rooms must share one deadline")
        .unwrap();
    assert_eq!(
        events.len(),
        16,
        "a stale queue or fallback cannot restart cache I/O"
    );
    assert_eq!(Arc::strong_count(&finish), 1);
}

#[tokio::test(start_paused = true)]
async fn failed_release_does_not_skip_other_rooms_or_retry_an_owner_mismatch() {
    let (registry, mut events, finish) = rooms(5, true).await;
    finish.add_permits(2);
    close_games(&registry).await.unwrap();
    let mut released = Vec::new();
    while let Some(id) = events.recv().await {
        released.push(id);
    }
    released.sort_unstable();
    assert_eq!(released, [1, 2, 3, 3, 4, 5]);
    assert_eq!(finish.available_permits(), 0);
}
