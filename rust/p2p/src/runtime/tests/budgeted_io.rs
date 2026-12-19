use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    sync::Semaphore,
};

use super::BudgetedIo;

#[tokio::test]
async fn successful_reads_hold_only_the_bytes_read_until_budget_is_taken() {
    let budget = Arc::new(Semaphore::new(16 * 1024));
    let (server, mut client) = duplex(16);
    let (mut server, read_budget) = BudgetedIo::new(server, Arc::clone(&budget));
    read_budget.assume_websocket_frames();
    let frame = [0x81, 0x05, b'h', b'e', b'l', b'l', b'o'];
    client.write_all(&frame).await.unwrap();

    let mut received = [0; 7];
    server.read_exact(&mut received).await.unwrap();
    assert_eq!(&received, &frame);
    assert_eq!(budget.available_permits(), 16 * 1024 - frame.len());

    let permits = read_budget.take();
    assert_eq!(
        permits
            .iter()
            .map(|permit| permit.num_permits())
            .sum::<usize>(),
        frame.len()
    );
    drop(permits);
    assert_eq!(budget.available_permits(), 16 * 1024);
}

#[tokio::test]
async fn pending_reads_do_not_reserve_memory() {
    let budget = Arc::new(Semaphore::new(16 * 1024));
    let (server, _client) = duplex(16);
    let (mut server, _) = BudgetedIo::new(server, Arc::clone(&budget));

    let result = tokio::time::timeout(Duration::from_millis(10), server.read(&mut [0; 8])).await;
    assert!(result.is_err());
    assert_eq!(budget.available_permits(), 16 * 1024);
}

#[tokio::test]
async fn reads_wait_for_shared_capacity_and_resume_when_it_is_released() {
    let budget = Arc::new(Semaphore::new(16 * 1024));
    let blocker = Arc::clone(&budget)
        .acquire_many_owned(16 * 1024)
        .await
        .unwrap();
    let (server, mut client) = duplex(16);
    let (mut server, read_budget) = BudgetedIo::new(server, Arc::clone(&budget));
    read_budget.assume_websocket_frames();
    let frame = [0x81, 0x01, b'x'];
    client.write_all(&frame).await.unwrap();

    let mut buffer = [0; 3];
    let mut read = Box::pin(server.read(&mut buffer));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut read)
            .await
            .is_err()
    );
    drop(blocker);
    assert_eq!(read.await.unwrap(), 3);
    assert_eq!(budget.available_permits(), 16 * 1024 - frame.len());
    drop(read_budget.take());
    assert_eq!(budget.available_permits(), 16 * 1024);
}

#[test]
fn frame_tracker_charges_fragmented_data_but_ignores_interleaved_control_frames() {
    let mut tracker = super::WebSocketFrameTracker::default();
    assert!(!tracker.contains_data_frame(b"GET / HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"));
    assert!(tracker.contains_data_frame(&[0x01, 0x02, b'a', b'b']));
    assert!(!tracker.contains_data_frame(&[0x89, 0x01, b'p']));
    assert!(tracker.contains_data_frame(&[0x80, 0x01, b'c']));
    assert!(!tracker.contains_data_frame(&[0x8a, 0x01, b'p']));
}

#[test]
fn frame_tracker_handles_partial_headers_and_extended_payload_lengths() {
    let mut tracker = super::WebSocketFrameTracker::default();
    tracker.upgraded = true;
    assert!(tracker.contains_data_frame(&[0x82]));
    assert!(tracker.contains_data_frame(&[126, 0, 126]));
    let payload = vec![b'x'; 126];
    assert!(tracker.contains_data_frame(&payload));
    assert!(!tracker.contains_data_frame(&[0x89, 0x01, b'p']));
}
