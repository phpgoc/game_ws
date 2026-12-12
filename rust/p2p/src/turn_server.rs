use std::{net::SocketAddr, sync::Arc};

#[cfg(test)]
use std::time::Duration;

use anyhow::Context;
use tokio::{net::UdpSocket, sync::watch};
use turn::{
    Error,
    auth::{AuthHandler, generate_auth_key},
    relay::{RelayAddressGenerator, relay_range::RelayAddressGeneratorRanges},
};
use util::{Conn, vnet::net::Net};

use crate::config::{EmbeddedTurnConfig, turn_password, unix_time};

mod diagnostics;
mod failure;
#[cfg(test)]
pub(crate) mod failure_fixture;
mod nonces;
mod relay;
mod request_limits;
mod runtime;
mod transport;
use relay::PortRangeRelayAddressGenerator;
use runtime::TurnRuntime;
use transport::{RelayAllocationBudget, TrackedConn, TrackedRelayAddressGenerator};

pub struct EmbeddedTurnServer {
    server: TurnRuntime,
    listen_addr: SocketAddr,
    transports_released: watch::Receiver<()>,
}

pub(crate) struct EmbeddedTurnListener {
    config: EmbeddedTurnConfig,
    socket: Arc<UdpSocket>,
    listen_addr: SocketAddr,
}

impl EmbeddedTurnListener {
    pub(crate) async fn bind(config: &EmbeddedTurnConfig) -> anyhow::Result<Self> {
        config.validate()?;
        let socket = Arc::new(
            UdpSocket::bind(config.listen_addr)
                .await
                .with_context(|| format!("bind embedded STUN/TURN at {}", config.listen_addr))?,
        );
        let listen_addr = socket.local_addr()?;
        Ok(Self {
            config: config.clone(),
            socket,
            listen_addr,
        })
    }

    pub(crate) fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub(crate) async fn start(self) -> anyhow::Result<EmbeddedTurnServer> {
        start_embedded_turn_on_conn(
            &self.config,
            self.socket,
            self.listen_addr,
            relay_generator(&self.config),
        )
        .await
    }
}

struct ExpiringAuthHandler {
    secret: String,
    realm: String,
    maximum_ttl_seconds: u64,
}

pub async fn start_embedded_turn(
    config: &EmbeddedTurnConfig,
) -> anyhow::Result<EmbeddedTurnServer> {
    EmbeddedTurnListener::bind(config).await?.start().await
}

fn relay_generator(config: &EmbeddedTurnConfig) -> Box<dyn RelayAddressGenerator + Send + Sync> {
    Box::new(PortRangeRelayAddressGenerator::new(
        RelayAddressGeneratorRanges {
            relay_address: config.public_ip,
            min_port: config.relay_min_port,
            max_port: config.relay_max_port,
            max_retries: 32,
            // 下游将此地址与端口拼接；IPv6 必须保留括号，才能直接解析为 SocketAddr。
            // 否则数字 IP 也会落入 blocking resolver，阻塞池拥堵时拖住顺序请求。
            address: if config.relay_bind_ip.is_ipv6() {
                format!("[{}]", config.relay_bind_ip)
            } else {
                config.relay_bind_ip.to_string()
            },
            net: Arc::new(Net::new(None)),
        },
    ))
}

async fn start_embedded_turn_on_conn(
    config: &EmbeddedTurnConfig,
    socket: Arc<dyn Conn + Send + Sync>,
    listen_addr: SocketAddr,
    relay: Box<dyn RelayAddressGenerator + Send + Sync>,
) -> anyhow::Result<EmbeddedTurnServer> {
    let (released, transports_released) = watch::channel(());
    let relay_budget = Arc::new(RelayAllocationBudget::default());
    let cleanup_failures = Arc::new(failure::CleanupFailures::default());
    let server = TurnRuntime::start(
        Arc::new(
            TrackedConn::control(socket, released.clone(), relay_budget.clone())
                .track_cleanup(cleanup_failures.clone()),
        ),
        Box::new(
            TrackedRelayAddressGenerator::new(
                relay,
                released,
                relay_budget,
                config.relay_min_port..=config.relay_max_port,
            )
            .track_cleanup(cleanup_failures.clone()),
        ),
        Arc::new(ExpiringAuthHandler {
            secret: config.turn_secret.clone(),
            realm: config.realm.clone(),
            maximum_ttl_seconds: config.credential_ttl_seconds,
        }),
        config.realm.clone(),
        cleanup_failures,
    )
    .context("start embedded STUN/TURN server")?;
    Ok(EmbeddedTurnServer {
        server,
        listen_addr,
        transports_released,
    })
}

impl EmbeddedTurnServer {
    pub(crate) async fn wait_stopped(&mut self) {
        self.server.wait_stopped().await;
    }

    pub async fn close(mut self) -> anyhow::Result<()> {
        let result = self
            .server
            .close()
            .await
            .context("close embedded TURN server");
        // allocation 的报文任务仍可能持有 relay；传输全部释放后才返回。
        let _ = self.transports_released.changed().await;
        result
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }
}

impl AuthHandler for ExpiringAuthHandler {
    fn auth_handle(
        &self,
        username: &str,
        realm: &str,
        _src_addr: SocketAddr,
    ) -> Result<Vec<u8>, Error> {
        // turn 将请求中的 realm 传入回调，不能直接按调用方给出的 realm 派生密钥。
        if realm != self.realm {
            return Err(Error::Other(
                "TURN realm does not match the configured realm".into(),
            ));
        }
        let (expires_at, session_id) = username
            .split_once(':')
            .ok_or_else(|| Error::Other("malformed time-windowed TURN username".into()))?;
        let expires_at = expires_at
            .parse::<u64>()
            .map_err(|_| Error::Other("malformed TURN credential expiry".into()))?;
        let session_id = session_id
            .parse::<u64>()
            .map_err(|_| Error::Other("malformed TURN session id".into()))?;
        let now = unix_time().map_err(|error| Error::Other(error.to_string()))?;
        if session_id == 0
            || expires_at < now
            || expires_at.saturating_sub(now) > self.maximum_ttl_seconds
        {
            return Err(Error::Other("expired or invalid TURN credential".into()));
        }
        let password = turn_password(&self.secret, username)
            .map_err(|error| Error::Other(error.to_string()))?;
        Ok(generate_auth_key(username, realm, &password))
    }
}

#[cfg(test)]
#[path = "turn_server/shutdown_tests.rs"]
mod shutdown_tests;

#[cfg(test)]
#[path = "turn_server/relay_tests.rs"]
mod relay_tests;

#[cfg(test)]
#[path = "turn_server/authentication_tests.rs"]
mod authentication_tests;

#[cfg(test)]
#[path = "turn_server/nonce_tests.rs"]
mod nonce_tests;

#[cfg(test)]
#[path = "turn_server/write_timeout_tests.rs"]
mod write_timeout_tests;

#[cfg(test)]
#[path = "turn_server/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "turn_server/receive_tests.rs"]
mod receive_tests;
