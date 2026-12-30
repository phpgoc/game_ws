use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    sync::Semaphore,
};

use super::BudgetedIo;

#[tokio::test]
async fn read_buf_appends_received_bytes_in_spare_capacity() {
    let budget = Arc::new(Semaphore::new(4096));
    let (server, mut client) = duplex(16);
    let (mut server, read_budget) = BudgetedIo::new(server, budget.clone());
    read_budget.assume_websocket_frames();
    client.write_all(&[0x81, 1, b'a']).await.unwrap();
    let mut bytes = Vec::with_capacity(128);
    bytes.push(7u8);
    assert_eq!(server.read_buf(&mut bytes).await.unwrap(), 3);
    assert_eq!(bytes, [7, 0x81, 1, b'a']);
    assert_eq!(budget.available_permits(), 4093);
    read_budget.clear();
    assert_eq!(budget.available_permits(), 4096);
}

#[tokio::test]
async fn one_byte_reads_keep_one_charge_until_the_whole_message_is_released() {
    let budget = Arc::new(Semaphore::new(8192));
    let (server, mut client) = duplex(8192);
    let (mut server, read_budget) = BudgetedIo::new(server, budget.clone());
    read_budget.assume_websocket_frames();
    let mut frame = vec![0x82, 126, 0x10, 0];
    frame.resize(4100, 42);
    client.write_all(&frame).await.unwrap();
    for byte in &frame {
        assert_eq!(server.read_u8().await.unwrap(), *byte);
    }
    let charge = read_budget.take().unwrap();
    assert_eq!(budget.available_permits(), 8192 - frame.len());
    assert_eq!(charge.num_permits(), frame.len());
    drop(charge);
    assert_eq!(budget.available_permits(), 8192);
}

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

    let permit = read_budget.take().unwrap();
    assert_eq!(permit.num_permits(), frame.len());
    drop(permit);
    assert_eq!(budget.available_permits(), 16 * 1024);
}

#[tokio::test]
async fn one_read_does_not_give_the_first_message_the_next_messages_budget() {
    let budget = Arc::new(Semaphore::new(256));
    let (server, mut client) = duplex(256);
    let (mut server, charges) = BudgetedIo::new(server, budget.clone());
    let first = [0x81, 0x81, 0, 0, 0, 0, b'a'];
    let fragment = [0x02, 0x81, 0, 0, 0, 0, b'b'];
    let ping = [0x89, 0x81, 0, 0, 0, 0, b'p'];
    let last = [0x80, 0x81, 0, 0, 0, 0, b'c'];
    let empty = [0x81, 0x80, 0, 0, 0, 0];
    let start = [
        b"GET / HTTP/1.1\r\n\r\n".as_slice(),
        &first,
        &fragment,
        &ping,
        &last[..1],
    ]
    .concat();
    client.write_all(&start).await.unwrap();
    assert_eq!(server.read(&mut [0; 128]).await.unwrap(), start.len());
    let a = charges.take().unwrap();
    assert_eq!(a.num_permits(), first.len());
    assert!(charges.take().is_none(), "the second message is incomplete");
    drop(a);
    assert_eq!(budget.available_permits(), 256 - fragment.len() - 1);
    let end = [&last[1..], &empty, &first[..2]].concat();
    client.write_all(&end).await.unwrap();
    assert_eq!(server.read(&mut [0; 128]).await.unwrap(), end.len());
    let b = charges.take().unwrap();
    let c = charges.take().unwrap();
    assert_eq!(b.num_permits(), fragment.len() + last.len());
    assert_eq!(c.num_permits(), empty.len());
    drop(c);
    assert_eq!(budget.available_permits(), 256 - b.num_permits() - 2);
    charges.clear();
    assert_eq!(budget.available_permits(), 256 - b.num_permits());
    drop(b);
    assert_eq!(budget.available_permits(), 256);
}

#[tokio::test(start_paused = true)]
async fn continuation_does_not_renew_a_message_but_a_new_fragment_in_the_same_read_does() {
    let (server, mut client) = duplex(128);
    let (mut server, charges) = BudgetedIo::new(server, Arc::new(Semaphore::new(128)));
    charges.assume_websocket_frames();
    let idle = Duration::from_secs(10);
    let mut bytes = [0; 32];
    client.write_all(&[0x01, 1, b'a']).await.unwrap();
    server.read_exact(&mut bytes[..3]).await.unwrap();
    tokio::time::advance(Duration::from_secs(9)).await;
    client.write_all(&[0x80, 0, 0x02, 1, b'b']).await.unwrap();
    server.read_exact(&mut bytes[..5]).await.unwrap();
    assert_eq!(charges.take().unwrap().num_permits(), 5);
    tokio::time::advance(Duration::from_secs(8)).await;
    client.write_all(&[0x00, 1, b'c', 0x89, 0]).await.unwrap();
    charges
        .read_with_timeout(idle, server.read_exact(&mut bytes[..5]))
        .await
        .unwrap()
        .unwrap();
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(
        charges
            .read_with_timeout(idle, async { panic!("must not poll an expired message") })
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_short_tail_can_finish_with_less_than_a_full_read_chunk_free() {
    for wait_for_capacity in [false, true] {
        let budget = Arc::new(Semaphore::new(super::READ_CHUNK_BYTES));
        let (server, mut client) = duplex(32);
        let (mut server, charges) = BudgetedIo::new(server, budget.clone());
        charges.assume_websocket_frames();
        client.write_all(&[0x81, 3, b'a', b'b']).await.unwrap();
        let mut buf = [0; super::READ_CHUNK_BYTES];
        assert_eq!(server.read(&mut buf).await.unwrap(), 4);
        let mut held = budget
            .clone()
            .try_acquire_many_owned(budget.available_permits() as u32)
            .unwrap();
        client.write_all(b"c").await.unwrap();
        if wait_for_capacity {
            let mut pending = Box::pin(server.read(&mut buf));
            assert!(futures_util::poll!(&mut pending).is_pending());
            drop(pending);
        }
        drop(held.split(1));
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), server.read(&mut buf))
                .await
                .expect("the final byte fits, even if the reader was queued")
                .unwrap(),
            1
        );
        assert_eq!(buf[0], b'c');
        let message = charges.take().unwrap();
        assert_eq!(message.num_permits(), 5);
        assert_eq!(budget.available_permits(), 0);
        drop(message);
        drop(held);
        assert_eq!(budget.available_permits(), super::READ_CHUNK_BYTES);
    }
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
    let mut completed = Default::default();
    assert_eq!(
        tracker.track(
            b"GET / HTTP/1.1\r\nUpgrade: websocket\r\n\r\n",
            &mut completed
        ),
        0
    );
    assert_eq!(tracker.track(&[0x01, 0x02, b'a', b'b'], &mut completed), 4);
    assert_eq!(tracker.track(&[0x89, 0x01, b'p'], &mut completed), 0);
    assert!(completed.is_empty());
    assert_eq!(tracker.track(&[0x80, 0x01, b'c'], &mut completed), 3);
    assert_eq!(tracker.track(&[0x8a, 0x01, b'p'], &mut completed), 0);
    assert_eq!(completed, [7]);
}

#[test]
fn frame_tracker_handles_partial_headers_and_extended_payload_lengths() {
    let mut tracker = super::WebSocketFrameTracker {
        upgraded: true,
        ..Default::default()
    };
    let mut completed = Default::default();
    assert_eq!(tracker.track(&[0x82], &mut completed), 1);
    assert_eq!(tracker.track(&[126, 0, 126], &mut completed), 3);
    let payload = vec![b'x'; 126];
    assert_eq!(tracker.track(&payload, &mut completed), 126);
    assert_eq!(tracker.track(&[0x89, 0x01, b'p'], &mut completed), 0);
    assert_eq!(completed, [130]);
}
