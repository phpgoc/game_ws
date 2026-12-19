use std::{future::pending, sync::Arc};

use share_type_public::GameId;

use crate::runtime::{
    UserRoomClaim, UserRoomClaimCache, UserRoomClaimFuture, UserRoomClaimOutcome,
    UserRoomClaimReservation,
};

struct NoopClaimCache;

impl UserRoomClaimCache for NoopClaimCache {
    fn claim(
        &self,
        _claim: UserRoomClaim,
        _session: String,
        _previous: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        Box::pin(async { Ok(UserRoomClaimOutcome::Inactive) })
    }

    fn release(&self, _claim: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }

    fn is_current_session(&self, _user_id: i32, _session_id: String) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }
}

fn reservation() -> Arc<UserRoomClaimReservation> {
    Arc::new(UserRoomClaimReservation::new(
        Arc::new(NoopClaimCache),
        UserRoomClaim {
            user_id: 1,
            game_id: GameId::DOMINOES,
            room_key: "claim-expiration-test".to_owned(),
            owner: "owner".to_owned(),
        },
    ))
}

#[tokio::test]
async fn repeated_expiration_replacements_keep_only_the_latest_timer_active() {
    let reservation = reservation();
    let mut timers = Vec::with_capacity(64);
    for _ in 0..64 {
        let timer = tokio::spawn(pending::<()>());
        reservation.replace_expiration_task(timer.abort_handle());
        timers.push(timer);
    }

    let current = timers.pop().expect("the final timer");
    for previous in timers {
        assert!(previous.await.unwrap_err().is_cancelled());
    }
    assert!(!current.is_finished());

    reservation.cancel_expiration_task();
    assert!(current.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn dropping_reservation_aborts_its_expiration_timer() {
    let reservation = reservation();
    let timer = tokio::spawn(pending::<()>());
    reservation.replace_expiration_task(timer.abort_handle());

    drop(reservation);

    assert!(timer.await.unwrap_err().is_cancelled());
}
