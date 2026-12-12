use super::*;
use tokio::net::UdpSocket;

mod even_port;
mod write_timeout;

struct FailingRelay(Arc<AtomicUsize>);

#[async_trait]
impl RelayAddressGenerator for FailingRelay {
    fn validate(&self) -> Result<(), turn::Error> {
        Ok(())
    }

    async fn allocate_conn(
        &self,
        _use_ipv4: bool,
        _requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(turn::Error::ErrTryAgain)
    }
}

struct SuccessfulRelay(Arc<AtomicUsize>);

#[async_trait]
impl RelayAddressGenerator for SuccessfulRelay {
    fn validate(&self) -> Result<(), turn::Error> {
        Ok(())
    }

    async fn allocate_conn(
        &self,
        _use_ipv4: bool,
        requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        self.0.fetch_add(1, Ordering::Relaxed);
        let socket = UdpSocket::bind("127.0.0.1:0")
            .await
            .map_err(|error| turn::Error::Other(error.to_string()))?;
        Ok((
            Arc::new(socket),
            SocketAddr::from(([127, 0, 0, 1], requested_port)),
        ))
    }
}

#[tokio::test]
async fn active_relay_socket_capacity_rejects_then_recovers_after_release() {
    let calls = Arc::new(AtomicUsize::new(0));
    let budget = Arc::new(RelayAllocationBudget {
        active_relays: Arc::new(Semaphore::new(1)),
        ..RelayAllocationBudget::default()
    });
    let (released, _finished) = watch::channel(());
    let generator = TrackedRelayAddressGenerator::new(
        Box::new(SuccessfulRelay(calls.clone())),
        released,
        budget.clone(),
        55_000..=55_000,
    );

    let (first, _) = generator.allocate_conn(true, 55_000).await.unwrap();
    assert_eq!(budget.active_relays.available_permits(), 0);
    assert!(matches!(
        generator.allocate_conn(true, 55_000).await,
        Err(turn::Error::ErrMaxRetriesExceeded)
    ));
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    drop(first);
    assert_eq!(budget.active_relays.available_permits(), 1);
    let (second, _) = generator.allocate_conn(true, 55_000).await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    drop(second);
}

#[tokio::test]
async fn failed_relay_attempts_are_bounded_and_only_control_datagrams_reset_budget() {
    let calls = Arc::new(AtomicUsize::new(0));
    let budget = Arc::new(RelayAllocationBudget::default());
    let (released, _finished) = watch::channel(());
    let generator = TrackedRelayAddressGenerator::new(
        Box::new(FailingRelay(calls.clone())),
        released.clone(),
        budget.clone(),
        55_000..=60_000,
    );
    for _ in 0..MAX_RELAY_ATTEMPTS_PER_DATAGRAM {
        assert!(matches!(
            generator.allocate_conn(true, 0).await,
            Err(turn::Error::ErrTryAgain)
        ));
    }
    assert!(matches!(
        generator.allocate_conn(true, 0).await,
        Err(turn::Error::ErrMaxRetriesExceeded)
    ));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        MAX_RELAY_ATTEMPTS_PER_DATAGRAM
    );
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay = TrackedConn::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        released.clone(),
    );
    sender
        .send_to(&[1], relay.local_addr().unwrap())
        .await
        .unwrap();
    relay.recv_from(&mut [0]).await.unwrap();
    assert!(matches!(
        generator.allocate_conn(true, 0).await,
        Err(turn::Error::ErrMaxRetriesExceeded)
    ));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        MAX_RELAY_ATTEMPTS_PER_DATAGRAM
    );
    let control = TrackedConn::control(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        released,
        budget.clone(),
    );
    sender
        .send_to(&[2], control.local_addr().unwrap())
        .await
        .unwrap();
    control.recv_from(&mut [0]).await.unwrap();
    assert!(matches!(
        generator.allocate_conn(true, 0).await,
        Err(turn::Error::ErrTryAgain)
    ));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        MAX_RELAY_ATTEMPTS_PER_DATAGRAM + 1
    );
    assert_eq!(
        budget.active_relays.available_permits(),
        MAX_ACTIVE_RELAY_SOCKETS,
        "failed relay attempts must return their capacity permits"
    );
}
