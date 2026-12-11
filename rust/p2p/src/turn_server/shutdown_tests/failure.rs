use super::*;
use futures_util::FutureExt;
use std::{
    panic::AssertUnwindSafe,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use turn::client::{Client, ClientConfig};

struct RecursivePayload(Arc<AtomicUsize>);

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(Self(self.0.clone()));
    }
}

struct CleanupConn {
    inner: Arc<dyn Conn + Send + Sync>,
    closes: Arc<AtomicUsize>,
    fail_close: AtomicBool,
    recursive: bool,
    dropped: Arc<AtomicUsize>,
    fail_receive: Option<watch::Receiver<bool>>,
}

#[async_trait]
impl Conn for CleanupConn {
    async fn connect(&self, address: SocketAddr) -> util::Result<()> {
        self.inner.connect(address).await
    }

    async fn recv(&self, buffer: &mut [u8]) -> util::Result<usize> {
        self.recv_from(buffer).await.map(|(size, _)| size)
    }

    async fn recv_from(&self, buffer: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        if let Some(failure) = &self.fail_receive {
            let mut failure = failure.clone();
            tokio::select! {
                _ = failure.wait_for(|failed| *failed) => {
                    std::panic::panic_any(RecursivePayload(self.dropped.clone()));
                }
                result = self.inner.recv_from(buffer) => result,
            }
        } else {
            self.inner.recv_from(buffer).await
        }
    }

    async fn send(&self, buffer: &[u8]) -> util::Result<usize> {
        self.inner.send(buffer).await
    }

    async fn send_to(&self, buffer: &[u8], address: SocketAddr) -> util::Result<usize> {
        self.inner.send_to(buffer, address).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }

    async fn close(&self) -> util::Result<()> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        if self.fail_close.swap(false, Ordering::SeqCst) {
            if self.recursive {
                std::panic::panic_any(RecursivePayload(self.dropped.clone()));
            }
            panic!("private-turn-close-failure");
        }
        self.inner.close().await
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

struct CleanupRelays {
    inner: Box<dyn RelayAddressGenerator + Send + Sync>,
    closes: Arc<AtomicUsize>,
}

#[async_trait]
impl RelayAddressGenerator for CleanupRelays {
    fn validate(&self) -> Result<(), Error> {
        self.inner.validate()
    }

    async fn allocate_conn(
        &self,
        use_ipv4: bool,
        port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), Error> {
        let (inner, address) = self.inner.allocate_conn(use_ipv4, port).await?;
        Ok((
            Arc::new(CleanupConn {
                inner,
                closes: self.closes.clone(),
                fail_close: AtomicBool::new(false),
                recursive: false,
                dropped: Arc::default(),
                fail_receive: None,
            }),
            address,
        ))
    }
}

#[tokio::test]
async fn control_close_panic_does_not_skip_live_relay_cleanup() {
    let config = super::super::tests::embedded_config();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let control_closes = Arc::new(AtomicUsize::new(0));
    let relay_closes = Arc::new(AtomicUsize::new(0));
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(CleanupConn {
            inner: Arc::new(socket),
            closes: control_closes.clone(),
            fail_close: AtomicBool::new(true),
            recursive: false,
            dropped: Arc::default(),
            fail_receive: None,
        }),
        address,
        Box::new(CleanupRelays {
            inner: relay_generator(&config),
            closes: relay_closes.clone(),
        }),
    )
    .await
    .unwrap();
    let ice = crate::config::IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .unwrap();
    let mut clients = Vec::new();
    let mut relays = Vec::new();
    let mut ports = Vec::new();
    for session in 1..=2 {
        let credentials = ice.issue_event(session, 0).unwrap().ice_servers.remove(1);
        let client = Client::new(ClientConfig {
            stun_serv_addr: address.to_string(),
            turn_serv_addr: address.to_string(),
            username: credentials.username.unwrap(),
            password: credentials.credential.unwrap(),
            realm: config.realm.clone(),
            software: "turn-close-failure-regression".into(),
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
        ports.push(relay.local_addr().unwrap());
        relays.push(relay);
        clients.push(client);
    }
    let result = tokio::time::timeout(Duration::from_secs(2), server.close()).await;
    // 先检查服务端回收；随后才关闭客户端，避免掩盖未调用 relay.close 的问题。
    let actual_relay_closes = relay_closes.load(Ordering::SeqCst);
    let actual_control_closes = control_closes.load(Ordering::SeqCst);
    let released = UdpSocket::bind(address).await.is_ok();
    let mut relay_released = true;
    for port in ports {
        relay_released &= UdpSocket::bind(port).await.is_ok();
    }
    for client in clients {
        client.close().await.unwrap();
    }
    drop(relays);
    assert_eq!(
        actual_relay_closes, 2,
        "every live relay must receive cleanup"
    );
    assert_eq!(
        actual_control_closes, 3,
        "both allocations and runtime close control"
    );
    assert!(released && relay_released);
    let error = result.expect("cleanup must complete").unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("TURN transport cleanup failed"), "{error}");
    assert!(!error.contains("private-turn-close-failure"), "{error}");
}

#[tokio::test]
async fn recursive_receive_and_close_panics_return_a_sanitized_error_after_cleanup() {
    const PROBE: &str = "P2P_TEST_RECURSIVE_TURN_CLEANUP";
    if std::env::var(PROBE).as_deref() != Ok("run") {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "turn_server::shutdown_tests::failure::recursive_receive_and_close_panics_return_a_sanitized_error_after_cleanup",
                "--nocapture",
            ])
            .env(PROBE, "run")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let config = super::super::tests::embedded_config();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let closes = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let (failure, signal) = watch::channel(false);
    let mut server = start_embedded_turn_on_conn(
        &config,
        Arc::new(CleanupConn {
            inner: Arc::new(socket),
            closes: closes.clone(),
            fail_close: AtomicBool::new(true),
            recursive: true,
            dropped: dropped.clone(),
            fail_receive: Some(signal),
        }),
        address,
        relay_generator(&config),
    )
    .await
    .unwrap();
    failure.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), server.wait_stopped())
        .await
        .unwrap();
    let outcome = AssertUnwindSafe(server.close()).catch_unwind().await;
    let error = match outcome {
        Ok(result) => result.unwrap_err(),
        Err(payload) => {
            std::mem::forget(payload);
            panic!("recursive TURN panic must not unwind into its host");
        }
    };
    assert_eq!(closes.load(Ordering::SeqCst), 1);
    assert_eq!(dropped.load(Ordering::SeqCst), 2);
    let message = format!("{error:#}");
    assert!(message.contains("TURN receive loop panicked"), "{message}");
    assert!(
        message.contains("TURN transport cleanup failed in 1 call(s)"),
        "cleanup failure must not be hidden by the receive-loop failure: {message}"
    );
    drop(error);
    let _rebound = UdpSocket::bind(address).await.unwrap();
}
