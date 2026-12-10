use super::*;
use async_trait::async_trait;
use std::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use stun::{
    agent::TransactionId,
    fingerprint::FINGERPRINT,
    message::{BINDING_REQUEST, BINDING_SUCCESS, Message},
};
use tokio::sync::{Mutex, Notify, mpsc};

struct BlockedResponse {
    socket: UdpSocket,
    requests: Mutex<mpsc::Receiver<Vec<u8>>>,
    responses: mpsc::Sender<Vec<u8>>,
    writes: AtomicUsize,
    block_on: usize,
    started: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

struct PendingSend(Arc<AtomicBool>);

impl Drop for PendingSend {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Conn for BlockedResponse {
    async fn connect(&self, address: SocketAddr) -> util::Result<()> {
        self.socket.connect(address).await.map_err(Into::into)
    }

    async fn recv(&self, buffer: &mut [u8]) -> util::Result<usize> {
        self.recv_from(buffer).await.map(|(size, _)| size)
    }

    async fn recv_from(&self, buffer: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        let packet = self
            .requests
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| util::Error::Other("test transport closed".into()))?;
        buffer[..packet.len()].copy_from_slice(&packet);
        Ok((packet.len(), "127.0.0.1:12345".parse().unwrap()))
    }

    async fn send(&self, buffer: &[u8]) -> util::Result<usize> {
        if self.writes.fetch_add(1, Ordering::SeqCst) == self.block_on {
            let _pending = PendingSend(self.cancelled.clone());
            self.started.notify_one();
            return std::future::pending().await;
        }
        self.responses
            .send(buffer.to_vec())
            .await
            .map_err(|_| util::Error::Other("test transport closed".into()))?;
        Ok(buffer.len())
    }

    async fn send_to(&self, buffer: &[u8], _address: SocketAddr) -> util::Result<usize> {
        self.send(buffer).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.socket.local_addr().map_err(Into::into)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

fn binding() -> Message {
    let mut message = Message::new();
    message
        .build(&[
            Box::new(TransactionId::new()),
            Box::new(BINDING_REQUEST),
            Box::new(FINGERPRINT),
        ])
        .unwrap();
    message
}

#[tokio::test(start_paused = true)]
async fn timed_out_control_response_allows_the_next_request() {
    #[cfg(feature = "official")]
    let logs = diagnostics::Logs::new();
    #[cfg(feature = "official")]
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    let (requests, input) = mpsc::channel(4);
    let (output, mut responses) = mpsc::channel(4);
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let config = super::tests::embedded_config();
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(BlockedResponse {
            socket,
            requests: Mutex::new(input),
            responses: output,
            writes: AtomicUsize::new(0),
            block_on: 0,
            started: started.clone(),
            cancelled: cancelled.clone(),
        }),
        address,
        relay_generator(&config),
    )
    .await
    .unwrap();
    requests.send(binding().raw).await.unwrap();
    started.notified().await;
    let next = binding();
    requests.send(next.raw.clone()).await.unwrap();
    tokio::time::advance(Duration::from_secs(10)).await;
    let raw = tokio::time::timeout(Duration::from_secs(1), responses.recv())
        .await
        .expect("a blocked response must not stop following TURN requests")
        .unwrap();
    let mut response = Message {
        raw,
        ..Default::default()
    };
    response.decode().unwrap();
    assert_eq!(response.typ, BINDING_SUCCESS);
    assert_eq!(response.transaction_id, next.transaction_id);
    assert!(cancelled.load(Ordering::SeqCst));
    #[cfg(feature = "official")]
    assert!(
        logs.output().is_empty(),
        "do not emit a warning per failed request"
    );
    server.close().await.unwrap();
    assert!(UdpSocket::bind(address).await.is_ok());
    #[cfg(feature = "official")]
    {
        let output = logs.output();
        assert_eq!(output.matches("embedded TURN request failures").count(), 1);
        assert!(output.contains("timeouts=1"));
        assert!(output.contains("io_failures=0"));
    }
}

#[cfg(feature = "official")]
#[tokio::test(start_paused = true)]
async fn idle_listener_reports_a_request_timeout_once_without_a_later_request() {
    let logs = diagnostics::Logs::new();
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    let (requests, input) = mpsc::channel(4);
    let (output, _responses) = mpsc::channel(4);
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let config = super::tests::embedded_config();
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(BlockedResponse {
            socket,
            requests: Mutex::new(input),
            responses: output,
            writes: AtomicUsize::new(0),
            block_on: 0,
            started: started.clone(),
            cancelled: cancelled.clone(),
        }),
        address,
        relay_generator(&config),
    )
    .await
    .unwrap();
    requests.send(binding().raw).await.unwrap();
    started.notified().await;
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::task::yield_now().await;
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(logs.output().is_empty());
    tokio::time::advance(Duration::from_secs(50)).await;
    tokio::task::yield_now().await;
    let output = logs.output();
    assert_eq!(output.matches("embedded TURN request failures").count(), 1);
    assert!(output.contains("timeouts=1"));
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    server.close().await.unwrap();
    assert_eq!(
        logs.output(),
        output,
        "idle sweeps and shutdown must not repeat the same failure"
    );
    assert!(UdpSocket::bind(address).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn stop_waits_for_the_current_response_deadline_then_releases_the_socket() {
    let (requests, input) = mpsc::channel(4);
    let (output, _responses) = mpsc::channel(4);
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let config = super::tests::embedded_config();
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(BlockedResponse {
            socket,
            requests: Mutex::new(input),
            responses: output,
            writes: AtomicUsize::new(0),
            block_on: 0,
            started: started.clone(),
            cancelled: cancelled.clone(),
        }),
        address,
        relay_generator(&config),
    )
    .await
    .unwrap();
    requests.send(binding().raw).await.unwrap();
    started.notified().await;
    let stopping = server.close();
    tokio::pin!(stopping);
    assert!(futures_util::poll!(&mut stopping).is_pending());
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(futures_util::poll!(&mut stopping).is_pending());
    assert!(!cancelled.load(Ordering::SeqCst));
    assert!(UdpSocket::bind(address).await.is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::timeout(Duration::from_secs(1), stopping)
        .await
        .expect("a pending UDP response must not indefinitely block shutdown")
        .unwrap();
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(UdpSocket::bind(address).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn stop_cleans_an_allocation_whose_success_response_is_stalled() {
    use crate::config::IceServiceConfig;
    use stun::{
        attributes::{ATTR_NONCE, ATTR_REALM, ATTR_USERNAME},
        integrity::MessageIntegrity,
        message::{CLASS_REQUEST, METHOD_ALLOCATE, MessageType},
        textattrs::{Nonce, Realm, Username},
    };
    use turn::proto::{PROTO_UDP, reqtrans::RequestedTransport};

    let (requests, input) = mpsc::channel(4);
    let (output, mut responses) = mpsc::channel(4);
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let config = super::tests::embedded_config();
    let server = start_embedded_turn_on_conn(
        &config,
        Arc::new(BlockedResponse {
            socket,
            requests: Mutex::new(input),
            responses: output,
            writes: AtomicUsize::new(0),
            block_on: 1,
            started: started.clone(),
            cancelled: cancelled.clone(),
        }),
        address,
        relay_generator(&config),
    )
    .await
    .unwrap();
    let mut initial = Message::new();
    initial
        .build(&[
            Box::new(TransactionId::new()),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
            Box::new(RequestedTransport {
                protocol: PROTO_UDP,
            }),
        ])
        .unwrap();
    requests.send(initial.raw).await.unwrap();
    let mut challenge = Message {
        raw: responses.recv().await.unwrap(),
        ..Default::default()
    };
    challenge.decode().unwrap();
    let nonce = Nonce::get_from_as(&challenge, ATTR_NONCE).unwrap();
    let credentials = IceServiceConfig::new(
        vec![format!("stun:{address}")],
        vec![format!("turn:{address}?transport=udp")],
        config.turn_secret.clone(),
        config.credential_ttl_seconds,
    )
    .unwrap()
    .issue_event(7, 0)
    .unwrap()
    .ice_servers
    .remove(1);
    let username = credentials.username.unwrap();
    let password = credentials.credential.unwrap();
    let mut allocation = Message::new();
    allocation
        .build(&[
            Box::new(TransactionId::new()),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
            Box::new(RequestedTransport {
                protocol: PROTO_UDP,
            }),
            Box::new(Username::new(ATTR_USERNAME, username.clone())),
            Box::new(Realm::new(ATTR_REALM, config.realm.clone())),
            Box::new(nonce),
            Box::new(MessageIntegrity::new_long_term_integrity(
                username,
                config.realm,
                password,
            )),
        ])
        .unwrap();
    requests.send(allocation.raw).await.unwrap();
    started.notified().await;
    let allocations = server
        .server
        .allocations
        .upgrade()
        .unwrap()
        .get_allocations_info(None)
        .await;
    assert_eq!(
        allocations.len(),
        1,
        "the pending success response must already own a live allocation"
    );
    let relay_address = allocations.values().next().unwrap().relay_addr;
    assert!(UdpSocket::bind(relay_address).await.is_err());
    let stopping = server.close();
    tokio::pin!(stopping);
    assert!(futures_util::poll!(&mut stopping).is_pending());
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::timeout(Duration::from_secs(1), stopping)
        .await
        .expect("stalled allocation response must not retain control or relay transports")
        .unwrap();
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(UdpSocket::bind(address).await.is_ok());
    assert!(UdpSocket::bind(relay_address).await.is_ok());
}
