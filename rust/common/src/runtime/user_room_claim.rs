use share_type_public::{GameId, WsOccupiedRoom};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{sync::Notify, task::AbortHandle};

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

#[derive(Default)]
pub(crate) struct UserRoomClaimTasks {
    pending: AtomicUsize,
    finished: Notify,
}

struct TaskCompletion(Arc<UserRoomClaimTasks>);

impl Drop for TaskCompletion {
    fn drop(&mut self) {
        if self.0.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.finished.notify_one();
        }
    }
}

impl UserRoomClaimTasks {
    pub(crate) fn spawn(
        self: &Arc<Self>,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Option<AbortHandle> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!("cannot schedule official room claim work without a Tokio runtime");
            return None;
        };
        self.pending.fetch_add(1, Ordering::AcqRel);
        // Capture the guard before the task is first polled so immediate cancellation is counted.
        let completion = TaskCompletion(Arc::clone(self));
        let task = runtime.spawn(async move {
            let _completion = completion;
            work.await;
        });
        Some(task.abort_handle())
    }

    pub(crate) async fn drain(&self) {
        loop {
            let finished = self.finished.notified();
            if self.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            finished.await;
        }
    }
}

/// 同一对象由 JOIN 暂存，成功后移交房间。替换座位、异常退房和解散都经过 Drop。
pub(crate) struct UserRoomClaimReservation {
    cache: Arc<dyn UserRoomClaimCache>,
    tasks: Arc<UserRoomClaimTasks>,
    pub(crate) claim: UserRoomClaim,
    released: bool,
    expiration_task: StdMutex<Option<AbortHandle>>,
}

impl UserRoomClaimReservation {
    pub(crate) fn new(
        cache: Arc<dyn UserRoomClaimCache>,
        tasks: Arc<UserRoomClaimTasks>,
        claim: UserRoomClaim,
    ) -> Self {
        Self {
            cache,
            tasks,
            claim,
            released: false,
            expiration_task: StdMutex::new(None),
        }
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

    pub(crate) async fn release(&mut self) {
        self.cancel_expiration_task();
        match self.cache.release(self.claim.clone()).await {
            Ok(_) => self.released = true,
            Err(error) => tracing::warn!(%error, "failed to release official room claim"),
        }
    }
}

impl Drop for UserRoomClaimReservation {
    fn drop(&mut self) {
        self.cancel_expiration_task();
        if self.released {
            return;
        }
        let cache = Arc::clone(&self.cache);
        let tasks = Arc::clone(&self.tasks);
        let claim = self.claim.clone();
        tasks.spawn(async move {
            if let Err(error) = cache.release(claim).await {
                tracing::warn!(%error, "failed to release official room claim");
            }
        });
    }
}
