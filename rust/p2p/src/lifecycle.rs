use std::future::Future;

use anyhow::Context;
use tokio::{sync::watch, task::JoinHandle};

struct OwnedService<T> {
    stop: watch::Sender<bool>,
    task: JoinHandle<anyhow::Result<T>>,
}

impl<T> Drop for OwnedService<T> {
    fn drop(&mut self) {
        // 取消宿主只通知停止，服务任务仍负责异步退房和关闭 TURN allocation。
        // 直接 abort 会跳过这些清理；宿主必须保持 Tokio 运行时存活。
        self.stop.send_replace(true);
    }
}

pub(crate) async fn run_owned<T, F>(
    service: impl FnOnce(watch::Receiver<bool>) -> F,
    mut external_stop: watch::Receiver<bool>,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    // The service task may run on another worker before this task forwards an
    // already-buffered external stop through the select below.
    let stopped_before_spawn = *external_stop.borrow() || external_stop.has_changed().is_err();
    let (stop, signal) = watch::channel(stopped_before_spawn);
    let mut owned = OwnedService {
        stop,
        task: tokio::spawn(service(signal)),
    };
    let result = tokio::select! {
        biased;
        _ = crate::runtime::wait_for_stop(&mut external_stop) => {
            owned.stop.send_replace(true);
            (&mut owned.task).await
        }
        result = &mut owned.task => result,
    };
    result.context("P2P service task failed")?
}
