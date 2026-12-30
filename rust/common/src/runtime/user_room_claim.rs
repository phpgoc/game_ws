use futures_util::{FutureExt, StreamExt};
use share_type_public::{GameId, WsOccupiedRoom};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
};
use tokio::task::AbortHandle;

#[path = "claim_tasks.rs"]
mod claim_tasks;
pub(crate) use claim_tasks::ClaimTasks as UserRoomClaimTasks;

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

    fn verify_server_lease(&self) -> UserRoomClaimFuture<bool> {
        Box::pin(async { Ok(true) })
    }
}

/// 同一对象由 JOIN 暂存，成功后移交房间。替换座位、异常退房和解散都经过 Drop。
pub(crate) struct UserRoomClaimReservation {
    cache: Arc<dyn UserRoomClaimCache>,
    tasks: Arc<UserRoomClaimTasks>,
    pub(crate) claim: UserRoomClaim,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    expiration_task: StdMutex<Option<AbortHandle>>,
}

impl UserRoomClaimReservation {
    pub(crate) fn try_new(
        cache: Arc<dyn UserRoomClaimCache>,
        tasks: Arc<UserRoomClaimTasks>,
        claim: UserRoomClaim,
    ) -> Option<Self> {
        Some(Self {
            slot: Some(tasks.reserve()?),
            cache,
            tasks,
            claim,
            expiration_task: StdMutex::new(None),
        })
    }

    pub(crate) fn replace_expiration_task(&self, task: AbortHandle) {
        let previous = self
            .expiration_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(task);
        if let Some(previous) = previous {
            previous.abort();
        }
    }

    pub(crate) fn cancel_expiration_task(&self) {
        let task = self
            .expiration_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = task {
            task.abort();
        }
    }

    pub(crate) fn finish_expiration_task(&self) {
        self.expiration_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    pub(super) fn mark_unclaimed(&mut self) {
        self.slot = None;
    }

    pub(crate) async fn release(&mut self) {
        self.cancel_expiration_task();
        release_claim(
            &self.tasks,
            &mut self.slot,
            self.cache.clone(),
            self.claim.clone(),
        )
        .await;
        self.slot = None;
    }
}

impl Drop for UserRoomClaimReservation {
    fn drop(&mut self) {
        self.cancel_expiration_task();
        let Some(slot) = self.slot.take() else { return };
        let cache = Arc::clone(&self.cache);
        let tasks = Arc::clone(&self.tasks);
        let claim = self.claim.clone();
        self.tasks.spawn(async move {
            release_claim(&tasks, &mut Some(slot), cache, claim).await;
        });
    }
}

async fn release_claim(
    tasks: &Arc<UserRoomClaimTasks>,
    slot: &mut Option<tokio::sync::OwnedSemaphorePermit>,
    cache: Arc<dyn UserRoomClaimCache>,
    claim: UserRoomClaim,
) {
    // 自定义缓存回调在构造或轮询时抛错，都不能跳过其他房间和已受理的结算。
    let release = tasks.release_tracked(slot, move || cache.release(claim.clone()));
    if let Err(payload) = std::panic::AssertUnwindSafe(release).catch_unwind().await {
        crate::callback::discard_callback_panic(payload);
        tasks.record_failure();
    }
}

pub(super) async fn release_all(claims: impl IntoIterator<Item = Arc<UserRoomClaimReservation>>) {
    futures_util::stream::iter(claims)
        .for_each_concurrent(claim_tasks::MAX_RELEASES, |claim| async move {
            if let Ok(mut reservation) = Arc::try_unwrap(claim) {
                reservation.release().await;
            }
        })
        .await;
}
