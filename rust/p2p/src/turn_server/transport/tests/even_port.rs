use super::*;
use std::{collections::HashSet, sync::Mutex};
use stun::{
    agent::TransactionId,
    message::{CLASS_REQUEST, METHOD_ALLOCATE, Message, MessageType},
};
use turn::proto::evenport::EvenPort;

fn allocate_request(even: bool) -> Message {
    let mut request = Message::new();
    let mut attributes: Vec<Box<dyn stun::message::Setter>> = vec![
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
    ];
    if even {
        attributes.push(Box::new(EvenPort::default()));
    }
    request.build(&attributes).unwrap();
    request
}

struct RecordingRelay {
    attempts: Arc<Mutex<Vec<u16>>>,
    available: Option<u16>,
}

#[async_trait]
impl RelayAddressGenerator for RecordingRelay {
    fn validate(&self) -> Result<(), turn::Error> {
        Ok(())
    }

    async fn allocate_conn(
        &self,
        _use_ipv4: bool,
        port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        self.attempts.lock().unwrap().push(port);
        if self.available == Some(port) {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let address = SocketAddr::from(([127, 0, 0, 1], port));
            Ok((Arc::new(socket), address))
        } else {
            Err(turn::Error::ErrTryAgain)
        }
    }
}

#[tokio::test]
async fn exhausted_even_port_candidates_are_distinct_in_range_and_bounded() {
    for (range, expected) in [
        (55_001..=55_001, 0),
        (55_001..=55_007, 3),
        (1..=u16::MAX, MAX_RELAY_ATTEMPTS_PER_DATAGRAM),
        (65_533..=65_535, 1),
    ] {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let budget = Arc::new(RelayAllocationBudget::default());
        budget.reset(&allocate_request(true).raw);
        let (released, _finished) = watch::channel(());
        let generator = TrackedRelayAddressGenerator::new(
            Box::new(RecordingRelay {
                attempts: attempts.clone(),
                available: None,
            }),
            released,
            budget,
            range.clone(),
        );
        assert!(matches!(
            generator.allocate_conn(true, 0).await,
            Err(turn::Error::ErrMaxRetriesExceeded)
        ));
        let calls = attempts.lock().unwrap();
        assert_eq!(calls.len(), expected);
        assert!(
            calls
                .iter()
                .all(|port| *port != 0 && port % 2 == 0 && range.contains(port))
        );
        assert_eq!(
            calls.iter().copied().collect::<HashSet<_>>().len(),
            calls.len()
        );
    }
}

#[tokio::test]
async fn successful_even_port_probe_and_final_allocation_share_the_request_budget() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let budget = Arc::new(RelayAllocationBudget {
        active_relays: Arc::new(tokio::sync::Semaphore::new(1)),
        ..RelayAllocationBudget::default()
    });
    let (released, _finished) = watch::channel(());
    let generator = TrackedRelayAddressGenerator::new(
        Box::new(RecordingRelay {
            attempts: attempts.clone(),
            available: Some(65_534),
        }),
        released,
        budget.clone(),
        65_533..=65_535,
    );
    budget.reset(&allocate_request(true).raw);
    let (probe, address) = generator.allocate_conn(true, 0).await.unwrap();
    assert_eq!(address.port(), 65_534);
    drop(probe);
    let (allocation, _) = generator.allocate_conn(true, address.port()).await.unwrap();
    assert_eq!(*attempts.lock().unwrap(), vec![65_534, 65_534]);
    assert_eq!(
        budget.remaining.load(Ordering::Relaxed),
        MAX_RELAY_ATTEMPTS_PER_DATAGRAM - 2
    );
    drop(allocation);
}

#[tokio::test]
async fn next_control_datagram_clears_even_port_hint_and_restores_normal_allocation() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let budget = Arc::new(RelayAllocationBudget::default());
    let (released, _finished) = watch::channel(());
    let generator = TrackedRelayAddressGenerator::new(
        Box::new(RecordingRelay {
            attempts: attempts.clone(),
            available: Some(0),
        }),
        released.clone(),
        budget.clone(),
        65_535..=65_535,
    );
    let control = TrackedConn::control(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        released,
        budget,
    );
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for packet in [allocate_request(false).raw, vec![0x40, 0, 0, 0], vec![0; 3]] {
        sender
            .send_to(&allocate_request(true).raw, control.local_addr().unwrap())
            .await
            .unwrap();
        control.recv_from(&mut [0; 1500]).await.unwrap();
        assert!(generator.allocate_conn(true, 0).await.is_err());
        sender
            .send_to(&packet, control.local_addr().unwrap())
            .await
            .unwrap();
        control.recv_from(&mut [0; 1500]).await.unwrap();
        let (connection, _) = generator.allocate_conn(true, 0).await.unwrap();
        drop(connection);
    }
    assert_eq!(*attempts.lock().unwrap(), vec![0, 0, 0]);
}

#[tokio::test]
async fn even_port_request_with_only_an_odd_port_does_not_bind_any_relay() {
    let calls = Arc::new(AtomicUsize::new(0));
    let budget = Arc::new(RelayAllocationBudget::default());
    let (released, _finished) = watch::channel(());
    let generator = TrackedRelayAddressGenerator::new(
        Box::new(FailingRelay(calls.clone())),
        released.clone(),
        budget.clone(),
        u16::MAX..=u16::MAX,
    );
    let control = TrackedConn::control(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        released,
        budget,
    );
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let request = allocate_request(true);
    sender
        .send_to(&request.raw, control.local_addr().unwrap())
        .await
        .unwrap();
    control.recv_from(&mut [0; 1500]).await.unwrap();
    assert!(generator.allocate_conn(true, 0).await.is_err());
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "an impossible even-port request must not bind odd ports"
    );
}
