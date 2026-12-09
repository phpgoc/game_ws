use std::{io::ErrorKind, net::SocketAddrV4, time::Duration};

use anyhow::Context;
use tokio::net::TcpListener;

use super::{GameRegistry, RuntimeConfig, RuntimeStats, StopSignal};
use crate::{cli::parse_bind_cli, net::resolve_host};

/// 已绑定且尚未接收连接的多游戏入口，可在数据库初始化前持有监听端口。
pub struct GameRegistryListener {
    config: RuntimeConfig,
    listener: TcpListener,
}

impl GameRegistryListener {
    /// 解析通用 CLI 并实际绑定端口；未指定端口时从 9001 开始寻找。
    pub async fn bind_with_cli(
        service_name: &'static str,
        idle_timeout: Duration,
    ) -> anyhow::Result<Self> {
        let cli = parse_bind_cli();
        Self::bind(service_name, idle_timeout, cli.host, cli.port).await
    }

    pub(super) async fn bind(
        service_name: &'static str,
        idle_timeout: Duration,
        host: Option<String>,
        port: Option<u16>,
    ) -> anyhow::Result<Self> {
        let host = resolve_host(host)?;
        let mut config = RuntimeConfig {
            service_name,
            listen_addr: String::new(),
            idle_timeout,
            heartbeat_interval: super::default_heartbeat_interval(idle_timeout),
        };
        config.validate()?;
        if let Some(port) = port {
            anyhow::ensure!(port > 9000, "port must be > 9000, got {port}");
        }
        let first = port.unwrap_or(9001);
        let last = port.unwrap_or(u16::MAX);
        for candidate in first..=last {
            let address = SocketAddrV4::new(host, candidate);
            match TcpListener::bind(address).await {
                Ok(listener) => {
                    config.listen_addr = listener.local_addr()?.to_string();
                    return Ok(Self { config, listener });
                }
                Err(error) if port.is_none() && error.kind() == ErrorKind::AddrInUse => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("bind {address} failed"));
                }
            }
        }
        anyhow::bail!("no bindable port found above 9000 for host {host}")
    }

    /// 消费已绑定端口并运行注册表；取消宿主仍沿用正常停服和任务排空语义。
    pub async fn run_until_stopped(
        self,
        registry: GameRegistry,
        stop_signal: StopSignal,
    ) -> anyhow::Result<RuntimeStats> {
        super::run_game_registry_runtime_until_stopped_inner(
            self.config,
            registry,
            stop_signal,
            None,
            Some(self.listener),
        )
        .await
    }
}

#[cfg(test)]
mod tests;
