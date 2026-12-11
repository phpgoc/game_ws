use super::*;
use crate::{
    runtime::{run_p2p_listener_until_stopped_with_options, wait_for_stop},
    turn_server::EmbeddedTurnServer,
};

pub(super) async fn run(
    listener: TcpListener,
    ice: IceServiceConfig,
    options: P2pRuntimeOptions,
    mut external_stop: watch::Receiver<bool>,
    ready: Option<SyncSender<P2pRuntimeStats>>,
    mut turn_server: EmbeddedTurnServer,
) -> anyhow::Result<P2pRuntimeStats> {
    let (stop, signal) = watch::channel(false);
    let signaling = run_p2p_listener_until_stopped_with_options(
        listener,
        ice,
        P2P_IDLE_TIMEOUT,
        P2P_HEARTBEAT_INTERVAL,
        signal,
        ready,
        options,
    );
    tokio::pin!(signaling);
    let (result, unexpected_turn_exit) = tokio::select! {
        biased;
        _ = wait_for_stop(&mut external_stop) => {
            stop.send_replace(true);
            (signaling.await, false)
        }
        _ = turn_server.wait_stopped() => {
            // 先检查中继故障，再轮询可能派发监听任务的信令 Future，
            // 避免已失败的 TURN 在多线程启动时仍短暂报告监听就绪。
            stop.send_replace(true);
            (signaling.await, true)
        }
        result = &mut signaling => (result, false),
    };
    let close_result = turn_server.close().await;
    match result {
        Ok(stats) => {
            close_result?;
            anyhow::ensure!(
                !unexpected_turn_exit,
                "embedded TURN server stopped unexpectedly"
            );
            Ok(stats)
        }
        Err(error) => match close_result {
            Ok(()) => Err(error),
            Err(close_error) => {
                let result =
                    Err(error.context(format!("TURN cleanup also failed: {close_error:#}")));
                #[cfg(feature = "official")]
                tracing::warn!(
                    error = %close_error,
                    "failed to close embedded TURN server after P2P runtime failure"
                );
                result
            }
        },
    }
}
