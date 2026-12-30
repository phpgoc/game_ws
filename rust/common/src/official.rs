use anyhow::Context;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Weak},
};
use tokio::sync::watch;

use crate::callback::{catch_callback, discard_callback_panic};

pub type OfficialTaskFuture = futures_util::future::BoxFuture<'static, anyhow::Result<()>>;

/// 由宿主绑定授权和后台任务的数据依赖。公共运行时不依赖私有数据库。
pub trait OfficialTaskScope: Send + Sync + std::fmt::Debug + 'static {
    fn authorize(&self, work: crate::JoinAuthorizationFuture) -> crate::JoinAuthorizationFuture;
    fn background(&self, work: OfficialTaskFuture) -> OfficialTaskFuture;
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OfficialTasks(Arc<std::sync::Mutex<OfficialTaskState>>);

#[derive(Debug, Default)]
struct OfficialTaskState {
    scope: Option<Arc<dyn OfficialTaskScope>>,
    closed: bool,
    tasks: tokio::task::JoinSet<anyhow::Result<()>>,
    failed_tasks: usize,
    rejected_tasks: usize,
}

pub(crate) struct OfficialTaskDrain {
    tasks: tokio::task::JoinSet<anyhow::Result<()>>,
    state: Arc<std::sync::Mutex<OfficialTaskState>>,
    failed_tasks: usize,
}

impl OfficialTasks {
    pub(crate) fn new(scope: Option<Arc<dyn OfficialTaskScope>>) -> Self {
        Self(Arc::new(std::sync::Mutex::new(OfficialTaskState {
            scope,
            ..Default::default()
        })))
    }

    pub(crate) fn spawn(
        &self,
        runtime: &tokio::runtime::Handle,
        future: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    ) -> bool {
        loop {
            let mut state = self.0.lock().unwrap();
            if state.closed {
                state.rejected_tasks = state.rejected_tasks.saturating_add(1);
                drop(state);
                tracing::error!("official task rejected after shutdown started");
                return false;
            }
            let Some(result) = state.tasks.try_join_next() else {
                if let Some(scope) = state.scope.clone() {
                    // 在已登记的任务中调用宿主，不能持锁执行外部回调。
                    let work = Box::pin(future);
                    state
                        .tasks
                        .spawn_on(async move { scope.background(work).await }, runtime);
                } else {
                    state.tasks.spawn_on(future, runtime);
                }
                return true;
            };
            count_task_failure(&result, &mut state.failed_tasks);
            // 错误析构可能访问任务登记器，不能持锁释放回调拥有的对象。
            drop(state);
            discard_task_result(result);
            // 锁外清理期间可能开始停服，再次取得锁后须重新核对准入。
        }
    }

    pub(crate) fn close(&self) -> OfficialTaskDrain {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        OfficialTaskDrain {
            tasks: std::mem::take(&mut state.tasks),
            state: Arc::clone(&self.0),
            // 已回收的异常也要计入停服结果，不必保留每条错误。
            failed_tasks: std::mem::take(&mut state.failed_tasks),
        }
    }
}

fn count_task_failure(
    result: &Result<anyhow::Result<()>, tokio::task::JoinError>,
    failed_tasks: &mut usize,
) {
    let failure_kind = match result {
        Ok(Ok(())) => return,
        Ok(Err(_)) => "task_error",
        Err(error) if error.is_panic() => "panic",
        Err(error) if error.is_cancelled() => "cancelled",
        Err(_) => "join_error",
    };
    *failed_tasks = failed_tasks.saturating_add(1);
    tracing::error!(failure_kind, "official background task failed");
}

fn discard_task_result(result: Result<anyhow::Result<()>, tokio::task::JoinError>) {
    match result {
        Ok(Err(error)) => {
            // 自定义 Error 的 Drop 也可能 panic，不能跳过其他已接受任务。
            let _ = catch_callback(|| drop(error));
        }
        Err(error) if error.is_panic() => discard_callback_panic(error.into_panic()),
        _ => {}
    }
}

pub(crate) async fn drain_official_tasks(mut drain: OfficialTaskDrain) -> usize {
    while let Some(result) = drain.tasks.join_next().await {
        count_task_failure(&result, &mut drain.failed_tasks);
        discard_task_result(result);
    }
    let rejected_tasks = {
        let mut state = drain.state.lock().unwrap();
        std::mem::take(&mut state.rejected_tasks)
    };
    drain.failed_tasks.saturating_add(rejected_tasks)
}

/// 官方任务回调可返回数据库错误；无需持久化的回调仍可以返回 `()`。
pub trait OfficialFinalizerOutput {
    fn into_result(self) -> anyhow::Result<()>;
}

impl OfficialFinalizerOutput for () {
    fn into_result(self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl<E: Into<anyhow::Error>> OfficialFinalizerOutput for Result<(), E> {
    fn into_result(self) -> anyhow::Result<()> {
        self.map_err(Into::into)
    }
}

/// `None` 表示主动跳过统计；建档失败必须使用 `Err`，由官方任务登记报告。
pub trait OfficialCreationOutput<T> {
    fn into_creation_result(self) -> anyhow::Result<Option<T>>;
}

impl<T> OfficialCreationOutput<T> for Option<T> {
    fn into_creation_result(self) -> anyhow::Result<Option<T>> {
        Ok(self)
    }
}

impl<T, E: Into<anyhow::Error>> OfficialCreationOutput<T> for Result<Option<T>, E> {
    fn into_creation_result(self) -> anyhow::Result<Option<T>> {
        self.map_err(Into::into)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficialPlayerSession {
    pub position: usize,
    pub session_id: String,
    pub user_id: Option<i32>,
}

#[derive(Debug)]
pub struct OfficialMatchInfo {
    pub id: i32,
    pub user_ids_by_position: HashMap<usize, i32>,
}

impl OfficialMatchInfo {
    pub fn user_id(&self, position: usize) -> Option<i32> {
        self.user_ids_by_position.get(&position).copied()
    }
}

/// 每场比赛独立持有创建结果，旧任务完成后不会写回同名房间。
/// 结算可以等待结果，避免发牌早于数据库创建时漏记第一轮。
#[derive(Debug, Clone)]
pub struct OfficialMatchHandle {
    result: watch::Receiver<Option<Arc<OfficialMatchInfo>>>,
    finished: watch::Sender<bool>,
    tasks: Weak<std::sync::Mutex<OfficialTaskState>>,
}

impl OfficialMatchHandle {
    pub(crate) fn spawn<End, Output>(
        runtime: &tokio::runtime::Handle,
        tasks: OfficialTasks,
        create: impl Future<Output = anyhow::Result<Option<(i32, HashMap<usize, i32>)>>>
        + Send
        + 'static,
        finish: impl FnOnce(i32) -> End + Send + 'static,
    ) -> Option<Self>
    where
        End: Future<Output = Output> + Send + 'static,
        Output: OfficialFinalizerOutput,
    {
        let (complete, result) = watch::channel(None);
        let (finished, mut ending) = watch::channel(false);
        if !tasks.spawn(runtime, async move {
            if let Some((id, user_ids_by_position)) =
                create.await.context("create official match")?
            {
                complete.send_replace(Some(Arc::new(OfficialMatchInfo {
                    id,
                    user_ids_by_position,
                })));
                drop(complete);
                while !*ending.borrow_and_update() {
                    if ending.changed().await.is_err() {
                        break;
                    }
                }
                finish(id)
                    .await
                    .into_result()
                    .with_context(|| format!("finish official match {id}"))?;
            }
            Ok(())
        }) {
            return None;
        }
        Some(Self {
            result,
            finished,
            tasks: Arc::downgrade(&tasks.0),
        })
    }

    pub(crate) fn ready(info: OfficialMatchInfo, tasks: OfficialTasks) -> Self {
        let (_, result) = watch::channel(Some(Arc::new(info)));
        let (finished, _) = watch::channel(false);
        Self {
            result,
            finished,
            tasks: Arc::downgrade(&tasks.0),
        }
    }

    /// 派发属于当前房间服务的结算任务，正常停服会等待已接受的任务完成。
    /// 返回 false 表示停服已开始，或当前线程没有 Tokio 运行时，任务没有派发。
    /// 回调在任务接受后由后台任务调用，构造 Future 时的 panic 也由任务边界隔离。
    pub fn spawn_settlement<Fut, Output>(
        &self,
        settlement: impl FnOnce(Self) -> Fut + Send + 'static,
    ) -> bool
    where
        Fut: Future<Output = Output> + Send + 'static,
        Output: OfficialFinalizerOutput,
    {
        let Some(tasks) = self.tasks.upgrade() else {
            tracing::error!("official settlement owner has been dropped");
            return false;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            let mut state = tasks.lock().unwrap();
            state.rejected_tasks = state.rejected_tasks.saturating_add(1);
            tracing::error!("official settlement requires a Tokio runtime");
            return false;
        };
        let handle = self.clone();
        OfficialTasks(tasks).spawn(&runtime, async move {
            settlement(handle)
                .await
                .into_result()
                .context("settle official round")
        })
    }

    /// 结束信号属于这场比赛；重复清理、延迟创建和同名新房间都不会改写目标。
    pub fn finish(&self) {
        self.finished.send_replace(true);
    }

    pub fn get(&self) -> Option<Arc<OfficialMatchInfo>> {
        self.result.borrow().clone()
    }

    pub async fn wait(&self) -> Option<Arc<OfficialMatchInfo>> {
        let mut result = self.result.clone();
        loop {
            if let Some(info) = result.borrow_and_update().clone() {
                return Some(info);
            }
            if result.changed().await.is_err() {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests;
