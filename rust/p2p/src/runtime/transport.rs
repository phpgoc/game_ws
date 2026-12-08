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
    // 首次调度前取消任务也会析构守卫，不能等 Future 开始执行后再创建。
    let guard = DisconnectOnExit(disconnect);
    tokio::spawn(async move {
        let _guard = guard;
        task.await;
    })
}

#[cfg(test)]
mod tests;
