use std::{
    any::Any,
    future::Future,
    net::SocketAddr,
    panic::{AssertUnwindSafe, catch_unwind},
};

use futures_util::FutureExt;
use tokio::task::{JoinError, JoinHandle};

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
        // 忽略 JoinError 会直接析构 panic 载荷；二次异常不能跳过后续退房。
        finish(reader, "reader");
        finish(writer, "writer");
        finish(heartbeat, "heartbeat");
    }
}

impl Drop for ConnectionTasks {
    fn drop(&mut self) {
        self.abort();
    }
}

pub(super) async fn supervise(
    connection: impl Future<Output = anyhow::Result<()>>,
    session_id: u64,
    peer: SocketAddr,
) {
    match AssertUnwindSafe(connection).catch_unwind().await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            super::transport_diagnostics::connection_failed(session_id, peer, &error);
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(error))) {
                discard_panic(payload);
            }
        }
        Err(payload) => {
            // handle_connection 已执行异步清理；不能记录异常文本或恢复受损状态。
            report_failure("connection", "panic");
            discard_panic(payload);
        }
    }
}

pub(super) fn finish(result: Result<(), JoinError>, task_kind: &'static str) {
    let Err(error) = result else { return };
    // JoinError 的 Display 可能包含原始 panic 文本，日志只保留固定分类。
    if error.is_panic() {
        report_failure(task_kind, "panic");
        discard_panic(error.into_panic());
    } else {
        report_failure(task_kind, "cancelled");
    }
}

fn report_failure(task_kind: &'static str, failure_kind: &'static str) {
    // 主连接会主动取消传输任务，正常取消不应产生错误日志。
    if failure_kind == "cancelled" && task_kind != "connection" {
        return;
    }
    #[cfg(feature = "official")]
    tracing::error!(task_kind, failure_kind, "p2p connection task failed");
    #[cfg(not(feature = "official"))]
    eprintln!("p2p connection task failed ({task_kind}, {failure_kind})");
}

fn discard_panic(payload: Box<dyn Any + Send>) {
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        // 二次异常的析构也可能继续 panic；只遗留这个异常对象，不递归析构。
        std::mem::forget(secondary);
    }
}

#[cfg(test)]
mod tests;
