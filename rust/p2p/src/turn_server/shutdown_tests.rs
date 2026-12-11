use super::*;
use async_trait::async_trait;
use std::any::Any;
use tokio::sync::Notify;

#[path = "shutdown_tests/failure.rs"]
mod failure;

struct PausedClose {
    socket: Arc<dyn Conn + Send + Sync>,
    closing: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Conn for PausedClose {
    async fn connect(&self, address: SocketAddr) -> util::Result<()> {
        self.socket.connect(address).await
    }

    async fn recv(&self, buffer: &mut [u8]) -> util::Result<usize> {
        self.socket.recv(buffer).await
    }

    async fn recv_from(&self, buffer: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        self.socket.recv_from(buffer).await
    }

    async fn send(&self, buffer: &[u8]) -> util::Result<usize> {
        self.socket.send(buffer).await
    }

    async fn send_to(&self, buffer: &[u8], address: SocketAddr) -> util::Result<usize> {
        self.socket.send_to(buffer, address).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.socket.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        self.closing.notify_one();
        self.release.notified().await;
        self.socket.close().await
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

struct PausedRelays {
    inner: Box<dyn RelayAddressGenerator + Send + Sync>,
    closing: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl RelayAddressGenerator for PausedRelays {
    fn validate(&self) -> Result<(), Error> {
        self.inner.validate()
    }

    async fn allocate_conn(
        &self,
        use_ipv4: bool,
        requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), Error> {
        let (socket, address) = self.inner.allocate_conn(use_ipv4, requested_port).await?;
        Ok((
            Arc::new(PausedClose {
                socket,
                closing: self.closing.clone(),
                release: self.release.clone(),
            }),
            address,
        ))
    }
}

#[tokio::test]
async fn close_waits_for_live_relay_cleanup_before_returning() {
    use crate::config::IceServiceConfig;
    use turn::client::{Client, ClientConfig};

    let closing = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let config = super::tests::embedded_config();
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(socket),
        address,
        Box::new(PausedRelays {
            inner: relay_generator(&config),
            closing: closing.clone(),
            release: release.clone(),
        }),
    )
    .await
    .unwrap();
    let ice = IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .unwrap();
    let event = ice.issue_event(7, 0).unwrap();
    let credentials = &event.ice_servers[1];
    let client = Client::new(ClientConfig {
        stun_serv_addr: address.to_string(),
        turn_serv_addr: address.to_string(),
        username: credentials.username.clone().unwrap(),
        password: credentials.credential.clone().unwrap(),
        realm: config.realm,
        software: "turn-cleanup-barrier-test".into(),
        rto_in_ms: 0,
        conn: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    let relay = tokio::time::timeout(Duration::from_secs(2), client.allocate())
        .await
        .unwrap()
        .unwrap();
    let relay_address = relay.local_addr().unwrap();
    let mut stopping = tokio::spawn(server.close());
    tokio::time::timeout(Duration::from_secs(2), closing.notified())
        .await
        .expect("TURN must reach live allocation cleanup");
    assert!(std::net::UdpSocket::bind(relay_address).is_err());
    let returned_early = tokio::time::timeout(Duration::from_millis(50), &mut stopping).await;
    release.notify_one();
    assert!(
        returned_early.is_err(),
        "TURN close returned before live relay cleanup finished"
    );
    tokio::time::timeout(Duration::from_secs(2), stopping)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // 客户端保持 allocation 存活，端口释放只能来自服务端关闭。
    assert!(std::net::UdpSocket::bind(address).is_ok());
    assert!(std::net::UdpSocket::bind(relay_address).is_ok());
    client.close().await.unwrap();
    drop(relay);
}

#[tokio::test]
async fn close_waits_for_control_socket_cleanup_before_returning() {
    let closing = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let config = super::tests::embedded_config();
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(PausedClose {
            socket: Arc::new(socket),
            closing: closing.clone(),
            release: release.clone(),
        }),
        address,
        relay_generator(&config),
    )
    .await
    .unwrap();
    let mut stopping = tokio::spawn(server.close());
    tokio::time::timeout(Duration::from_secs(2), closing.notified())
        .await
        .expect("TURN read loop must reach socket cleanup");
    assert!(std::net::UdpSocket::bind(address).is_err());
    let returned_early = tokio::time::timeout(Duration::from_millis(50), &mut stopping).await;
    release.notify_one();
    assert!(
        returned_early.is_err(),
        "TURN close returned while the control socket was still held by cleanup"
    );
    tokio::time::timeout(Duration::from_secs(2), stopping)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(std::net::UdpSocket::bind(address).is_ok());
}

#[tokio::test]
async fn cancelling_close_keeps_control_cleanup_owned_until_the_barrier_is_released() {
    let closing = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let config = super::tests::embedded_config();
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(PausedClose {
            socket: Arc::new(socket),
            closing: closing.clone(),
            release: release.clone(),
        }),
        address,
        relay_generator(&config),
    )
    .await
    .unwrap();
    let mut released = server.transports_released.clone();
    let stopping = tokio::spawn(server.close());
    tokio::time::timeout(Duration::from_secs(2), closing.notified())
        .await
        .unwrap();
    stopping.abort();
    assert!(stopping.await.unwrap_err().is_cancelled());
    assert!(std::net::UdpSocket::bind(address).is_err());
    release.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(2), released.changed())
        .await
        .expect("cancelled close must still finish transport cleanup");
    assert!(finished.is_err(), "all transport senders must be released");
    assert!(std::net::UdpSocket::bind(address).is_ok());
}

#[tokio::test]
async fn dropping_turn_handle_still_closes_its_transport() {
    let config = super::tests::embedded_config();
    let server = start_embedded_turn(&config).await.unwrap();
    let address = server.listen_addr();
    let mut released = server.transports_released.clone();
    drop(server);
    let finished = tokio::time::timeout(Duration::from_secs(2), released.changed())
        .await
        .expect("dropped handle must still stop the TURN runtime");
    assert!(finished.is_err());
    assert!(std::net::UdpSocket::bind(address).is_ok());
}
