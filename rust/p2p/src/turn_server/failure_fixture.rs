use super::*;
use async_trait::async_trait;
use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Clone)]
pub(crate) enum Failure {
    Receive,
    Panic,
    ClosePanic,
    Io {
        kind: std::io::ErrorKind,
        remaining: Arc<AtomicUsize>,
    },
}

impl Failure {
    pub(crate) fn io(kind: std::io::ErrorKind, count: usize) -> (Self, Arc<AtomicUsize>) {
        let remaining = Arc::new(AtomicUsize::new(count));
        (
            Self::Io {
                kind,
                remaining: remaining.clone(),
            },
            remaining,
        )
    }

    fn is_pending(&self) -> bool {
        match self {
            Self::Io { remaining, .. } => remaining.load(Ordering::Relaxed) > 0,
            Self::Receive | Self::Panic => true,
            Self::ClosePanic => false,
        }
    }
}

struct FailingConn {
    socket: UdpSocket,
    failure: watch::Receiver<Option<Failure>>,
    cleanup: Option<(Arc<Notify>, watch::Receiver<bool>)>,
}

pub(crate) async fn start(
    config: &EmbeddedTurnConfig,
) -> (EmbeddedTurnServer, watch::Sender<Option<Failure>>) {
    start_with_cleanup(config, None).await
}

pub(crate) async fn start_with_paused_cleanup(
    config: &EmbeddedTurnConfig,
) -> (
    EmbeddedTurnServer,
    watch::Sender<Option<Failure>>,
    Arc<Notify>,
    watch::Sender<bool>,
) {
    let closing = Arc::new(Notify::new());
    let (release, signal) = watch::channel(false);
    let (server, fail) = start_with_cleanup(config, Some((closing.clone(), signal))).await;
    (server, fail, closing, release)
}

async fn start_with_cleanup(
    config: &EmbeddedTurnConfig,
    cleanup: Option<(Arc<Notify>, watch::Receiver<bool>)>,
) -> (EmbeddedTurnServer, watch::Sender<Option<Failure>>) {
    let socket = UdpSocket::bind(config.listen_addr).await.unwrap();
    let address = socket.local_addr().unwrap();
    let (fail, failure) = watch::channel(None);
    let server = start_embedded_turn_on_conn(
        config,
        Arc::new(FailingConn {
            socket,
            failure,
            cleanup,
        }),
        address,
        relay_generator(config),
    )
    .await
    .unwrap();
    (server, fail)
}

#[async_trait]
impl Conn for FailingConn {
    async fn connect(&self, address: SocketAddr) -> util::Result<()> {
        self.socket.connect(address).await.map_err(Into::into)
    }

    async fn recv(&self, buffer: &mut [u8]) -> util::Result<usize> {
        self.recv_from(buffer).await.map(|(size, _)| size)
    }

    async fn recv_from(&self, buffer: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        let mut failure = self.failure.clone();
        tokio::select! {
            biased;
            failed = failure.wait_for(|failure| failure.as_ref().is_some_and(Failure::is_pending)) => {
                match failed.expect("keep failure sender alive").as_ref().unwrap() {
                    Failure::Receive => Err(util::Error::Other("injected TURN receive failure".into())),
                    Failure::Panic => panic!("injected TURN receive panic"),
                    Failure::Io { kind, remaining } => {
                        remaining.fetch_sub(1, Ordering::Relaxed);
                        Err(std::io::Error::from(*kind).into())
                    }
                    Failure::ClosePanic => Err(util::Error::Other(
                        "close-only failure was requested during receive".into(),
                    )),
                }
            }
            result = self.socket.recv_from(buffer) => result.map_err(Into::into),
        }
    }

    async fn send(&self, buffer: &[u8]) -> util::Result<usize> {
        self.socket.send(buffer).await.map_err(Into::into)
    }

    async fn send_to(&self, buffer: &[u8], address: SocketAddr) -> util::Result<usize> {
        self.socket
            .send_to(buffer, address)
            .await
            .map_err(Into::into)
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.socket.local_addr().map_err(Into::into)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        if let Some((closing, signal)) = &self.cleanup {
            closing.notify_one();
            let mut signal = signal.clone();
            let _ = signal.wait_for(|released| *released).await;
        }
        if matches!(&*self.failure.borrow(), Some(Failure::ClosePanic)) {
            panic!("private-turn-close-failure");
        }
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}
