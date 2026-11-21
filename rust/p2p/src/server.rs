use std::{sync::mpsc::SyncSender, time::Duration};

use tokio::net::TcpListener;
use tokio::sync::watch;

#[cfg(target_os = "android")]
use ws_common::StopSignal;

#[cfg(test)]
use crate::turn_server::start_embedded_turn;
use crate::{
    config::{IceServiceConfig, P2pServiceConfig},
    runtime::{P2pRuntimeOptions, P2pRuntimeStats},
    turn_server::EmbeddedTurnListener,
};

pub const P2P_DEFAULT_PORT: u16 = 9005;

pub const P2P_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
pub const P2P_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
pub const P2P_SERVICE_NAME: &str = "p2p";

mod shutdown;
mod supervision;
pub use shutdown::P2pShutdownSignal;
mod cli;
pub use cli::parse_listen_addr;
#[cfg(test)]
mod tests;

/// Own both listening sockets without starting signaling or TURN tasks.
/// Dropping this value during startup releases both sockets synchronously.
pub struct P2pServerListener {
    listener: TcpListener,
    turn_listener: EmbeddedTurnListener,
    ice: IceServiceConfig,
    options: P2pRuntimeOptions,
}

impl P2pServerListener {
    pub async fn bind_with_cli() -> anyhow::Result<Self> {
        let config = P2pServiceConfig::from_env()?;
        let listen_addr = parse_listen_addr()?;
        #[cfg(feature = "official")]
        let options = crate::official::runtime_options();
        #[cfg(not(feature = "official"))]
        let options = P2pRuntimeOptions::default();
        Self::bind(&listen_addr, config, options).await
    }

    pub async fn bind(
        listen_addr: &str,
        config: P2pServiceConfig,
        options: P2pRuntimeOptions,
    ) -> anyhow::Result<Self> {
        options.validate()?;
        config.validate()?;
        let listener = TcpListener::bind(listen_addr).await?;
        Self::on_listener(listener, config, options).await
    }

    async fn on_listener(
        listener: TcpListener,
        config: P2pServiceConfig,
        options: P2pRuntimeOptions,
    ) -> anyhow::Result<Self> {
        options.validate()?;
        config.validate()?;
        let turn_listener = EmbeddedTurnListener::bind(&config.turn).await?;
        let ice = config.ice_for_bound_turn(turn_listener.listen_addr())?;
        Ok(Self {
            listener,
            turn_listener,
            ice,
            options,
        })
    }

    pub async fn run_until_stopped(
        self,
        signal: watch::Receiver<bool>,
    ) -> anyhow::Result<P2pRuntimeStats> {
        self.run_with_ready(signal, None).await
    }

    async fn run_with_ready(
        self,
        signal: watch::Receiver<bool>,
        ready: Option<SyncSender<P2pRuntimeStats>>,
    ) -> anyhow::Result<P2pRuntimeStats> {
        crate::lifecycle::run_owned(move |signal| self.run_inner(signal, ready), signal).await
    }

    async fn run_inner(
        self,
        signal: watch::Receiver<bool>,
        ready: Option<SyncSender<P2pRuntimeStats>>,
    ) -> anyhow::Result<P2pRuntimeStats> {
        let Self {
            listener,
            turn_listener,
            ice,
            options,
        } = self;
        let listen_addr = listener.local_addr()?;
        let turn_server = turn_listener.start().await?;
        #[cfg(feature = "official")]
        tracing::debug!(service = P2P_SERVICE_NAME, listen = %listen_addr, "p2p signaling server listening");
        #[cfg(not(feature = "official"))]
        println!("p2p signaling server listening on {listen_addr}");
        #[cfg(feature = "official")]
        tracing::debug!(
            service = P2P_SERVICE_NAME,
            listen = %turn_server.listen_addr(),
            "p2p embedded STUN/TURN server listening"
        );
        #[cfg(not(feature = "official"))]
        println!(
            "p2p embedded STUN/TURN server listening on {}",
            turn_server.listen_addr()
        );
        supervision::run(listener, ice, options, signal, ready, turn_server).await
    }
}

/// Run the game-agnostic signaling server and its embedded UDP STUN/TURN
/// service. Android/Kotlin wrappers can construct [`P2pServiceConfig`] and
/// drive this function from the same Rust runtime without starting another
/// native process.
pub async fn run_p2p_server(listen_addr: &str, config: P2pServiceConfig) -> anyhow::Result<()> {
    run_p2p_server_with_options(listen_addr, config, P2pRuntimeOptions::default()).await
}

pub async fn run_p2p_server_with_options(
    listen_addr: &str,
    config: P2pServiceConfig,
    options: P2pRuntimeOptions,
) -> anyhow::Result<()> {
    let (_stop, signal) = watch::channel(false);
    run_p2p_server_until_stopped(listen_addr, config, options, signal).await
}

async fn run_p2p_server_until_stopped(
    listen_addr: &str,
    config: P2pServiceConfig,
    options: P2pRuntimeOptions,
    stop_signal: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    P2pServerListener::bind(listen_addr, config, options)
        .await?
        .run_until_stopped(stop_signal)
        .await
        .map(|_| ())
}

pub async fn run_p2p_server_on_listener_until_stopped(
    listener: TcpListener,
    config: P2pServiceConfig,
    stop_signal: watch::Receiver<bool>,
    ready: SyncSender<P2pRuntimeStats>,
) -> anyhow::Result<P2pRuntimeStats> {
    run_p2p_server_on_listener_until_stopped_with_options(
        listener,
        config,
        stop_signal,
        ready,
        P2pRuntimeOptions::default(),
    )
    .await
}

pub async fn run_p2p_server_on_listener_until_stopped_with_options(
    listener: TcpListener,
    config: P2pServiceConfig,
    stop_signal: watch::Receiver<bool>,
    ready: SyncSender<P2pRuntimeStats>,
    options: P2pRuntimeOptions,
) -> anyhow::Result<P2pRuntimeStats> {
    P2pServerListener::on_listener(listener, config, options)
        .await?
        .run_with_ready(stop_signal, Some(ready))
        .await
}

pub async fn run_p2p_server_with_cli() -> anyhow::Result<()> {
    let shutdown = P2pShutdownSignal::new()?;
    let (stop, signal) = watch::channel(false);
    shutdown
        .run_until_shutdown(run_p2p_server_with_cli_until_stopped(signal), stop)
        .await
}

/// 使用命令行配置运行服务，停止信号由宿主提供；不注册系统信号。
pub async fn run_p2p_server_with_cli_until_stopped(
    signal: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    P2pServerListener::bind_with_cli()
        .await?
        .run_until_stopped(signal)
        .await
        .map(|_| ())
}
#[cfg(target_os = "android")]
pub async fn run_p2p_android_runtime_until_stopped_with_ready(
    listen_addr: String,
    stop_signal: StopSignal,
    ready: SyncSender<P2pRuntimeStats>,
) -> anyhow::Result<P2pRuntimeStats> {
    let listener = TcpListener::bind(listen_addr).await?;
    let secret = format!(
        "lan-game-android-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos(),
    );
    let config = P2pServiceConfig::for_lan_embedded(0, secret)?;
    run_p2p_server_on_listener_until_stopped(listener, config, stop_signal.into_receiver(), ready)
        .await
}
