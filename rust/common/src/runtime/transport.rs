use std::future::Future;

use tokio::{sync::watch, task::JoinHandle};

pub(super) struct ConnectionTasks {
    pub(super) reader: JoinHandle<()>,
    pub(super) writer: JoinHandle<()>,
    pub(super) heartbeat: JoinHandle<()>,
}

impl ConnectionTasks {
    fn abort(&self) {
        self.reader.abort();
        self.writer.abort();
        self.heartbeat.abort();
    }

    pub(super) async fn shutdown(&mut self) {
        self.abort();
        let (reader, writer, heartbeat) =
            tokio::join!(&mut self.reader, &mut self.writer, &mut self.heartbeat);
        // JoinError 可能拥有析构时再次 panic 的载荷；不能因此跳过会话清理。
        for (task_kind, result) in [
            ("reader", reader),
            ("writer", writer),
            ("heartbeat", heartbeat),
        ] {
            if let Err(error) = result
                && error.is_panic()
            {
                // 不格式化 JoinError，其 Display 可能包含客户端相关的异常原文。
                tracing::error!(task_kind, "websocket transport task panicked");
                crate::callback::discard_callback_panic(error.into_panic());
            }
        }
    }
}

impl Drop for ConnectionTasks {
    fn drop(&mut self) {
        self.abort();
    }
}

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
