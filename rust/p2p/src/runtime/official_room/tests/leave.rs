use super::*;
use serde_json::json;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn receive(client: &mut Client, field: &str, expected: i32) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value[field] == expected {
                    return value;
                }
            }
        }
    })
    .await
    .expect("expected signaling response")
}

#[tokio::test]
async fn close_after_leave_ack_returns_capacity_without_a_second_room_lock() {
    check_leave(false).await;
}

#[tokio::test]
async fn close_during_claim_release_returns_capacity_and_finishes_release() {
    check_leave(true).await;
}

async fn check_leave(block_release: bool) {
    let context = test_context().await;
    let (user, first) = test_session(&context, "departing").await;
    let (_, second) = test_session(&context, "remaining").await;
    let mut options = crate::official::runtime_options(context.clone());
    options.max_connections = 2;
    let (stop, stats, address, server) = crate::runtime::shutdown_tests::start(options).await;
    let url = format!("ws://{address}");
    let (mut client, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    for (socket, name, token) in [(&mut client, "a", first), (&mut peer, "b", second)] {
        socket.send(Message::Text(json!({
            "route": P2pRoutes::JOIN as i32,
            "data": {"game":"xiangqi", "room":"leave-test", "name":name, "session_id":token},
        }).to_string().into())).await.unwrap();
        let reply = receive(socket, "route", P2pRoutes::JOIN as i32).await;
        assert_eq!(reply["code"], WsResponseCode::JOINED as i32);
    }
    let (tasks, owner) = {
        let state = stats.state.lock().await;
        let claim = state
            .claims
            .active
            .values()
            .find(|r| r.user == user)
            .unwrap();
        (state.claims.release_tasks.clone(), claim.owner.clone())
    };
    let gate = Semaphore::new(0);
    let mut occupied = Box::pin(occupy_release_slots(&tasks, &gate));
    if block_release {
        assert!(futures_util::poll!(&mut occupied).is_pending());
    }
    client
        .send(Message::Text(
            json!({
                "route": P2pRoutes::LEAVE as i32, "data": {"request_id":"leave-1"},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    receive(&mut peer, "code", P2pWsCode::PEER_LEFT as i32).await;
    if !block_release {
        let ack = receive(&mut client, "route", P2pRoutes::LEAVE as i32).await;
        assert_eq!(ack["code"], WsResponseCode::OK as i32);
        assert_eq!(ack["request_id"], "leave-1");
    }
    assert_eq!(
        run(&context, game_room::owns_user_room(user, &owner))
            .await
            .unwrap(),
        block_release
    );
    let locked = stats.state.lock().await;
    assert_eq!(locked.memberships.len(), 1);
    assert_eq!(locked.claims.active.len(), 1);
    assert!(locked.claims.away.is_empty());
    client.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("LEAVE has committed; disconnect must not reacquire the room lock");
    let (_replacement, _) = connect_async(&url).await.unwrap();
    drop(locked);
    if block_release {
        gate.add_permits(claim_tasks::MAX_RELEASES);
        occupied.await;
    }
    tokio::time::timeout(Duration::from_secs(2), tasks.drain())
        .await
        .unwrap();
    assert!(
        !run(&context, game_room::owns_user_room(user, &owner))
            .await
            .unwrap()
    );
    stop.send(true).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count(), 0);
    assert_eq!(stopped.room_count().await, 0);
    context.close().await;
}
