use std::{future::Future, pin::Pin};

use share_type_public::GameId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserRoomClaim {
    pub user_id: i32,
    pub game_id: GameId,
    pub room_key: String,
    pub server_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserRoomClaimOutcome {
    Claimed,
    AlreadyClaimed,
    Conflict,
}

pub type UserRoomClaimFuture<T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'static>>;

/// 官方服务可注入跨实例共享的用户房间占用缓存。
pub trait UserRoomClaimCache: Send + Sync + 'static {
    fn claim(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<UserRoomClaimOutcome>;
    fn release(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<bool>;
    fn is_current_session(&self, user_id: i32, session_id: String) -> UserRoomClaimFuture<bool>;
}

pub(crate) struct UserRoomClaimReservation {
    cache: std::sync::Arc<dyn UserRoomClaimCache>,
    claim: UserRoomClaim,
    newly_claimed: bool,
    resolved: bool,
}

impl UserRoomClaimReservation {
    pub(crate) fn new(
        cache: std::sync::Arc<dyn UserRoomClaimCache>,
        claim: UserRoomClaim,
        newly_claimed: bool,
    ) -> Self {
        Self {
            cache,
            claim,
            newly_claimed,
            resolved: false,
        }
    }

    pub(crate) fn commit(&mut self) {
        self.resolved = true;
    }

    pub(crate) async fn release(&mut self) {
        self.resolved = true;
        if self.newly_claimed {
            if let Err(error) = self.cache.release(self.claim.clone()).await {
                tracing::warn!(%error, "failed to roll back official room claim");
            }
        }
    }
}

impl Drop for UserRoomClaimReservation {
    fn drop(&mut self) {
        if self.resolved || !self.newly_claimed {
            return;
        }
        let cache = std::sync::Arc::clone(&self.cache);
        let claim = self.claim.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = cache.release(claim).await {
                    tracing::warn!(%error, "failed to roll back official room claim");
                }
            });
        }
    }
}
