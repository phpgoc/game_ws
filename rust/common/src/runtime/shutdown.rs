use super::RuntimeStopHandle;
use std::future::Future;

/// 命令行宿主可在数据库、模型等初始化前注册系统停服信号。
/// 必须在 Tokio 运行时中创建；嵌入式宿主仍应使用自己的停止通道。
pub struct RuntimeShutdownSignal {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
}

impl RuntimeShutdownSignal {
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

    /// 信号到达时通知停止并继续等待原 Future，保留启动与排空阶段的所有权。
    /// Future 必须使用对应停止通道；不强制取消初始化、数据库写入或后台排空。
    pub async fn run_until_shutdown<T>(
        self,
        runtime: impl Future<Output = anyhow::Result<T>>,
        stop: RuntimeStopHandle,
    ) -> anyhow::Result<T> {
        tokio::pin!(runtime);
        tokio::select! {
            biased;
            result = self.wait() => {
                stop.stop();
                let drained = runtime.await;
                result?;
                drained
            }
            result = &mut runtime => result,
        }
    }
}

pub(super) async fn run_until_shutdown<T>(
    runtime: impl Future<Output = anyhow::Result<T>>,
    stop: RuntimeStopHandle,
) -> anyhow::Result<T> {
    // 在首次轮询运行时之前注册信号，避免端口已经监听但停服信号仍使用默认处理。
    RuntimeShutdownSignal::new()?
        .run_until_shutdown(runtime, stop)
        .await
}
