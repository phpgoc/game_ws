use share_type_public::{GameId, WsOccupiedRoom};
use std::{future::Future, pin::Pin, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserRoomClaim {
    pub user_id: i32,
    pub game_id: GameId,
    pub room_key: String,
    pub owner: String,
}

pub enum UserRoomClaimOutcome {
    Claimed,
    Conflict(WsOccupiedRoom),
    Inactive,
}

pub type UserRoomClaimFuture<T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'static>>;

pub trait UserRoomClaimCache: Send + Sync + 'static {
    fn claim(
        &self,
        claim: UserRoomClaim,
        session: String,
        previous: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome>;
    fn release(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<bool>;
    fn is_current_session(&self, user_id: i32, session_id: String) -> UserRoomClaimFuture<bool>;
}

/// 同一对象由 JOIN 暂存，成功后移交房间。替换座位、异常退房和解散都经过 Drop。
pub(crate) struct UserRoomClaimReservation {
    cache: Arc<dyn UserRoomClaimCache>,
    pub(crate) claim: UserRoomClaim,
    released: bool,
}

impl UserRoomClaimReservation {
    pub(crate) fn new(cache: Arc<dyn UserRoomClaimCache>, claim: UserRoomClaim) -> Self {
        Self {
            cache,
            claim,
            released: false,
        }
    }

    pub(crate) async fn release(&mut self) {
        match self.cache.release(self.claim.clone()).await {
            Ok(_) => self.released = true,
            Err(error) => tracing::warn!(%error, "failed to release official room claim"),
        }
    }
}

impl Drop for UserRoomClaimReservation {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let cache = Arc::clone(&self.cache);
        let claim = self.claim.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = cache.release(claim).await {
                    tracing::warn!(%error, "failed to release official room claim");
                }
            });
        }
    }
}
