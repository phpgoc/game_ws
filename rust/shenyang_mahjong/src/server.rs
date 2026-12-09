//! 沈阳麻将服务端启动配置。
//!
//! 运行时参数保持与通用 ws runtime 的心跳、空闲回收和服务名契约一致；
//! 牌局规则本身不应在这里初始化或修改。

use std::time::Duration;

use ws_common::{
    RuntimeConfig, RuntimeStats, StopSignal, run_room_runtime_until_stopped_with_ready,
};

use crate::game::ShenyangMahjongGameHandler;

pub const SHENYANG_MAHJONG_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
pub const SHENYANG_MAHJONG_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub const SHENYANG_MAHJONG_SERVICE_NAME: &str = "shenyang_mahjong";

pub fn shenyang_mahjong_runtime_config(
    service_name: &'static str,
    listen_addr: String,
) -> RuntimeConfig {
    // 嵌入式运行时与统一服务保持相同的心跳和空闲超时约定。
    RuntimeConfig {
        service_name,
        listen_addr,
        idle_timeout: SHENYANG_MAHJONG_IDLE_TIMEOUT,
        heartbeat_interval: SHENYANG_MAHJONG_HEARTBEAT_INTERVAL,
    }
}

pub async fn run_shenyang_mahjong_runtime_until_stopped_with_ready(
    listen_addr: String,
    stop_signal: StopSignal,
    ready: std::sync::mpsc::SyncSender<RuntimeStats>,
) -> anyhow::Result<RuntimeStats> {
    run_room_runtime_until_stopped_with_ready(
        shenyang_mahjong_runtime_config(SHENYANG_MAHJONG_SERVICE_NAME, listen_addr),
        ShenyangMahjongGameHandler::default(),
        stop_signal,
        ready,
    )
    .await
}

#[cfg(test)]
#[path = "server/tests.rs"]
mod tests;
