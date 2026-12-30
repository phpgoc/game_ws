use super::*;

#[tokio::test]
async fn unregistered_close_returns_connection_slot_before_room_unlocks() {
    let (stop, stats, url, task) = start(P2pRuntimeOptions {
        max_connections: 1,
        ..Default::default()
    })
    .await;
    let locked = stats.state.lock().await;
    let (mut client, _) = connect_async(&url).await.unwrap();
    let bytes = send_join(&mut client, "first").await;
    budget_is(&locked.queue_budgets.inbound, MAX_RUNTIME_BYTES - bytes).await;
    client.close(None).await.unwrap();
    budget_is(&locked.queue_budgets.inbound, MAX_RUNTIME_BYTES).await;
    clients_are(&stats, 0).await;
    let (mut next, _) = connect_async(&url).await.unwrap();
    drop(locked);
    join(&mut next, "replacement").await;
    finish(stop, &stats, task).await;
}

#[derive(Clone, Copy)]
enum Disconnect {
    Close,
    Abrupt,
    OutboundOverflow,
    InboundOverflow,
    RequestDeadline,
    Stop,
}

#[tokio::test]
async fn rejected_repeat_join_still_leaves_the_original_room_on_disconnect() {
    let (stop, stats, url, task) = start(P2pRuntimeOptions::default()).await;
    let (mut client, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut client, "owner").await;
    join(&mut peer, "peer").await;
    send_join(&mut client, "duplicate").await;
    let result = receive(&mut client, |value| value["route"] == P2pRoutes::JOIN as i32).await;
    assert_eq!(result["code"], WsResponseCode::NO_PERMISSION as i32);
    client.close(None).await.unwrap();
    receive(&mut peer, |value| value["code"] == P2pWsCode::PEER_LEFT as i32).await;
    assert_eq!(stats.state.lock().await.memberships.len(), 1);
    finish(stop, &stats, task).await;
}

#[tokio::test]
async fn peer_close_returns_inbound_budget_before_waiting_for_room_cleanup() {
    check_disconnect(Disconnect::Close).await;
}

#[tokio::test]
async fn abrupt_close_returns_inbound_budget_before_waiting_for_room_cleanup() {
    check_disconnect(Disconnect::Abrupt).await;
}

#[tokio::test]
async fn outbound_overflow_returns_inbound_budget_before_waiting_for_room_cleanup() {
    check_disconnect(Disconnect::OutboundOverflow).await;
}

#[tokio::test]
async fn inbound_overflow_returns_inbound_budget_before_waiting_for_room_cleanup() {
    check_disconnect(Disconnect::InboundOverflow).await;
}

#[tokio::test]
async fn request_deadline_returns_inbound_budget_while_room_is_locked() {
    check_disconnect(Disconnect::RequestDeadline).await;
}

#[tokio::test]
async fn stop_returns_inbound_budget_before_waiting_for_room_cleanup() {
    check_disconnect(Disconnect::Stop).await;
}

async fn check_disconnect(end: Disconnect) {
    const AVAILABLE: usize = 4096;
    let (stop, stats, url, task) = start(P2pRuntimeOptions::default()).await;
    let (mut client, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut client, "closing").await;
    join(&mut peer, "peer").await;
    let (budgets, sender) = {
        let state = stats.state.lock().await;
        let sender = state.rooms.values().next().unwrap().peers[0]
            .as_ref()
            .unwrap()
            .sender
            .clone();
        (Arc::clone(&state.queue_budgets), sender)
    };
    budget_is(&budgets.inbound, MAX_RUNTIME_BYTES).await;
    let reserved = Arc::clone(&budgets.inbound)
        .try_acquire_many_owned((MAX_RUNTIME_BYTES - AVAILABLE) as u32)
        .unwrap();

    // 真实请求等待共享状态锁，读取任务仍继续接收后续帧。
    // 不向生产运行时添加钩子，也不依赖 socket 缓冲区大小。
    let locked = stats.state.lock().await;
    let request = json!({"route": P2pRoutes::REFRESH_ICE_CONFIG as i32, "data": null}).to_string();
    let queued_bytes = AVAILABLE - request.len();
    client.send(Message::Text(request.into())).await.unwrap();
    client
        .send(Message::Text("x".repeat(queued_bytes).into()))
        .await
        .unwrap();
    budget_is(&budgets.inbound, 0).await;

    // 通过后续 Ping 的回包确认半条消息已经读入，避免断连先于分片到达。
    const FRAGMENT: usize = 16 * 1024;
    client
        .send(Message::Frame(Frame::message(
            vec![b'x'; FRAGMENT],
            OpCode::Data(Data::Text),
            false,
        )))
        .await
        .unwrap();
    client.send(Message::Ping(vec![42].into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(client.next().await.unwrap().unwrap(), Message::Pong(data) if data[..] == [42]) {
                break;
            }
        }
    })
    .await
    .expect("reader must process the fragment before cancellation");
    assert!(budgets.inbound_transport.available_permits() <= MAX_RUNTIME_BYTES - FRAGMENT);

    let mut client = Some(client);
    match end {
        Disconnect::Close => client.as_mut().unwrap().close(None).await.unwrap(),
        Disconnect::Abrupt => drop(client.take()),
        Disconnect::OutboundOverflow => {
            // 同一线程不让 writer 运行，确定性制造发送队列积压。
            assert!(
                (0..=OUTBOUND_QUEUE_CAPACITY)
                    .any(|_| { sender.send(Message::Text("queued".into())).is_err() })
            );
        }
        Disconnect::InboundOverflow => client
            .as_mut()
            .unwrap()
            .send(Message::Frame(Frame::message(
                b"overflow".to_vec(),
                OpCode::Data(Data::Continue),
                true,
            )))
            .await
            .unwrap(),
        Disconnect::RequestDeadline => {
            // Ping 已获响应，未触及 60 秒空闲超时。
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
            tokio::time::resume();
        }
        Disconnect::Stop => {
            stop.send(true).unwrap();
        }
    }
    let closed = if let Some(client) = client.as_mut() {
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(message)) = client.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        })
        .await
        .is_ok()
    } else {
        true
    };
    let released = tokio::time::timeout(Duration::from_millis(500), async {
        while budgets.inbound.available_permits() != AVAILABLE
            || budgets.inbound_transport.available_permits() != MAX_RUNTIME_BYTES
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let remaining = MAX_RUNTIME_BYTES - budgets.inbound_transport.available_permits();
    assert_eq!(
        locked.memberships.len(),
        2,
        "room cleanup still waits for its lock"
    );
    assert!(!task.is_finished());
    if released {
        // 验证额度确实可以再次分配，且仍未释放房间锁。
        let reusable = Arc::clone(&budgets.inbound)
            .try_acquire_many_owned(AVAILABLE as u32)
            .unwrap();
        drop(reusable);
    }
    drop(locked);

    if !matches!(end, Disconnect::Stop) {
        clients_are(&stats, 1).await;
        receive(&mut peer, |value| {
            value["code"] == P2pWsCode::PEER_LEFT as i32
        })
        .await;
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        join(&mut replacement, "replacement").await;
        assert_eq!(stats.state.lock().await.memberships.len(), 2);
    }
    finish(stop, &stats, task).await;
    assert_eq!(budgets.inbound.available_permits(), AVAILABLE);
    drop(reserved);
    assert_eq!(budgets.inbound.available_permits(), MAX_RUNTIME_BYTES);
    assert_eq!(budgets.outbound.available_permits(), MAX_RUNTIME_BYTES);
    assert!(
        closed,
        "disconnect must finish transport shutdown before room cleanup"
    );
    assert!(
        released,
        "queued and partial frames must release their budget before room cleanup; {remaining} transport bytes still held"
    );
}
