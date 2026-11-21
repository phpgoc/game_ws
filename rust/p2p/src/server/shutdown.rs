use std::future::Future;
use tokio::sync::watch;

/// 在 Tokio 运行时中同步注册命令行停服信号，可早于数据库等异步初始化。
/// 嵌入接口仍使用宿主自己的停止通道，不应接管宿主进程信号。
pub struct P2pShutdownSignal {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
}

impl P2pShutdownSignal {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
            #[cfg(unix)]
            interrupt: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?,
            #[cfg(windows)]
            interrupt: tokio::signal::windows::ctrl_c()?,
        })
    }

    async fn wait(mut self) -> std::io::Result<()> {
        #[cfg(unix)]
        tokio::select! {
            _ = self.terminate.recv() => {},
            _ = self.interrupt.recv() => {},
        }
        #[cfg(windows)]
        self.interrupt.recv().await;
        #[cfg(not(any(unix, windows)))]
        tokio::signal::ctrl_c().await?;
        Ok(())
    }

    /// 信号到达后通知停止，并等待原 Future 完成初始化与清理，保留其错误。
    /// runtime 必须使用对应停止通道；这里不会取消数据库初始化或 TURN 清理。
    pub async fn run_until_shutdown<T>(
        self,
        runtime: impl Future<Output = anyhow::Result<T>>,
        stop: watch::Sender<bool>,
    ) -> anyhow::Result<T> {
        tokio::pin!(runtime);
        tokio::select! {
            biased;
            result = self.wait() => {
                let _ = stop.send(true);
                let drained = runtime.await;
                result?;
                drained
            }
            result = &mut runtime => result,
        }
    }
}
