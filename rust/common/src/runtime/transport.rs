use std::future::Future;

use tokio::{sync::watch, task::JoinHandle};

struct DisconnectOnExit(watch::Sender<bool>);

impl Drop for DisconnectOnExit {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

pub(super) fn spawn(
    task: impl Future<Output = ()> + Send + 'static,
    disconnect: watch::Sender<bool>,
) -> JoinHandle<()> {
    // 先创建守卫再移动进 Future，任务在首次轮询前被取消也会通知连接清理。
    let guard = DisconnectOnExit(disconnect);
    tokio::spawn(async move {
        let _guard = guard;
        task.await;
    })
}

#[cfg(test)]
mod tests;
