use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpStream, sync::Notify};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    },
};

use super::super::MAX_RUNTIME_BYTES;
use crate::runtime::*;

#[path = "websocket/cleanup.rs"]
mod cleanup;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start(
    options: P2pRuntimeOptions,
) -> (
    watch::Sender<bool>,
    P2pRuntimeStats,
    String,
    tokio::task::JoinHandle<anyhow::Result<P2pRuntimeStats>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let ice = IceServiceConfig::new(
        vec!["stun:stun.example.test:3478".into()],
        vec!["turn:turn.example.test:3478?transport=udp".into()],
        "shared-budget-test".into(),
        600,
    )
    .unwrap();
    let (stop, signal) = watch::channel(false);
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_p2p_listener_until_stopped_with_options(
        listener,
        ice,
        Duration::from_secs(60),
        Duration::from_secs(60),
        signal,
        Some(ready),
        options,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    (stop, stats, url, task)
}

async fn send_join(client: &mut Client, name: &str) -> usize {
    let message = json!({"route": P2pRoutes::JOIN as i32, "data": {
        "game": "xiangqi", "room": "budget-room", "name": name, "session_id": name,
    }})
    .to_string();
    let bytes = message.len();
    client.send(Message::Text(message.into())).await.unwrap();
    bytes
}

async fn receive(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if predicate(&value) {
                    break value;
                }
            }
        }
    })
    .await
    .expect("expected signaling event")
}

async fn join(client: &mut Client, name: &str) {
    send_join(client, name).await;
    let response = receive(client, |value| value["route"] == P2pRoutes::JOIN as i32).await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
}

async fn budget_is(budget: &tokio::sync::Semaphore, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while budget.available_permits() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("network queues must retain their runtime byte budget");
}

async fn clients_are(stats: &P2pRuntimeStats, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("overflow must clean only the offending connection");
}

async fn finish(
    stop: watch::Sender<bool>,
    stats: &P2pRuntimeStats,
    task: tokio::task::JoinHandle<anyhow::Result<P2pRuntimeStats>>,
) {
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count(), 0);
    assert_eq!(stats.room_count().await, 0);
}

#[tokio::test]
async fn inbound_runtime_overflow_cancels_only_the_joiner_and_budget_recovers() {
    check_inbound(false).await;
}

#[tokio::test]
async fn stop_returns_queued_and_in_flight_inbound_runtime_budget() {
    check_inbound(true).await;
}

async fn check_inbound(stop_while_pending: bool) {
    const AVAILABLE: usize = 4096;
    const PAYLOAD_BYTES: usize = 2048;
    let entered = Arc::new(Notify::new());
    let options = P2pRuntimeOptions::turn_permission_gated(Arc::new({
        let entered = Arc::clone(&entered);
        move |session| {
            let entered = Arc::clone(&entered);
            Box::pin(async move {
                if session.is_some_and(|value| value.starts_with("slow")) {
                    entered.notify_one();
                    std::future::pending::<()>().await;
                }
                true
            })
        }
    }));
    let (stop, stats, url, task) = start(options).await;
    let budgets = Arc::clone(&stats.state.lock().await.queue_budgets);
    // 预留其余总额度，模拟其他连接已占用的空间，避免回归需要分配 64 MiB 消息。
    let reserved = Arc::clone(&budgets.inbound)
        .try_acquire_many_owned((MAX_RUNTIME_BYTES - AVAILABLE) as u32)
        .unwrap();
    let mut clients = Vec::new();
    let mut join_bytes = 0;
    let mut first_join_bytes = 0;
    for name in ["slow-first", "slow-second"] {
        let (mut client, _) = connect_async(&url).await.unwrap();
        let bytes = send_join(&mut client, name).await;
        if first_join_bytes == 0 {
            first_join_bytes = bytes;
        }
        join_bytes += bytes;
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        clients.push(client);
    }
    budget_is(&budgets.inbound, AVAILABLE - join_bytes).await;
    clients[0]
        .send(Message::Text("x".repeat(PAYLOAD_BYTES).into()))
        .await
        .unwrap();
    budget_is(&budgets.inbound, AVAILABLE - join_bytes - PAYLOAD_BYTES).await;

    if !stop_while_pending {
        clients[1]
            .send(Message::Text("y".repeat(PAYLOAD_BYTES).into()))
            .await
            .unwrap();
        clients_are(&stats, 1).await;
        budget_is(
            &budgets.inbound,
            AVAILABLE - first_join_bytes - PAYLOAD_BYTES,
        )
        .await;
        assert_eq!(
            stats.room_count().await,
            0,
            "cancelled joins cannot retain phantom peers"
        );
        drop(clients);
        clients_are(&stats, 0).await;
        budget_is(&budgets.inbound, AVAILABLE).await;
        let (mut healthy, _) = connect_async(&url).await.unwrap();
        join(&mut healthy, "healthy").await;
        assert_eq!(stats.room_count().await, 1);
    }
    finish(stop, &stats, task).await;
    assert_eq!(budgets.inbound.available_permits(), AVAILABLE);
    drop(reserved);
    assert_eq!(budgets.inbound.available_permits(), MAX_RUNTIME_BYTES);
    assert_eq!(budgets.outbound.available_permits(), MAX_RUNTIME_BYTES);
}

#[tokio::test]
async fn outbound_runtime_overflow_releases_the_peer_seat_and_keeps_the_other_peer_usable() {
    let (stop, stats, url, task) = start(P2pRuntimeOptions::default()).await;
    let (mut slow, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    join(&mut slow, "slow").await;
    join(&mut peer, "peer").await;
    let (sender, budgets) = {
        let state = stats.state.lock().await;
        let sender = state.rooms.values().next().unwrap().peers[0]
            .as_ref()
            .unwrap()
            .sender
            .clone();
        (sender, Arc::clone(&state.queue_budgets))
    };
    budget_is(&budgets.outbound, MAX_RUNTIME_BYTES).await;
    let reserved = Arc::clone(&budgets.outbound)
        .try_acquire_many_owned((MAX_RUNTIME_BYTES - 2048) as u32)
        .unwrap();
    assert_eq!(
        sender.send(Message::Text("x".repeat(4096).into())),
        Err(super::super::SendError::Full),
        "a payload within the connection limit must still respect the shared runtime budget",
    );
    clients_are(&stats, 1).await;
    receive(&mut peer, |value| {
        value["code"] == P2pWsCode::PEER_LEFT as i32
    })
    .await;
    assert_eq!(stats.state.lock().await.memberships.len(), 1);
    drop(reserved);
    budget_is(&budgets.outbound, MAX_RUNTIME_BYTES).await;
    let (mut replacement, _) = connect_async(&url).await.unwrap();
    join(&mut replacement, "replacement").await;
    assert_eq!(stats.state.lock().await.memberships.len(), 2);
    finish(stop, &stats, task).await;
    assert_eq!(budgets.inbound.available_permits(), MAX_RUNTIME_BYTES);
    assert_eq!(budgets.outbound.available_permits(), MAX_RUNTIME_BYTES);
}

#[tokio::test]
async fn incomplete_websocket_message_holds_transport_budget_until_disconnect() {
    let (stop, stats, url, task) = start(P2pRuntimeOptions::default()).await;
    let budgets = Arc::clone(&stats.state.lock().await.queue_budgets);
    let mut client = connect_async(&url).await.unwrap().0;
    let mut fragment = b"{\"route\":5902,\"data\":{\"padding\":\"".to_vec();
    fragment.extend(vec![b'x'; 512 * 1024]);

    client
        .send(Message::Frame(Frame::message(
            fragment,
            OpCode::Data(Data::Text),
            false,
        )))
        .await
        .unwrap();

    client.send(Message::Ping(vec![1].into())).await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        while budgets.inbound_transport.available_permits() > MAX_RUNTIME_BYTES - 256 * 1024 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("incomplete message bytes must be charged before a full WebSocket message arrives");

    client
        .send(Message::Frame(Frame::message(
            b"\"}}".to_vec(),
            OpCode::Data(Data::Continue),
            true,
        )))
        .await
        .unwrap();
    let response = receive(&mut client, |value| value["route"] == 5902).await;
    assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
    budget_is(&budgets.inbound_transport, MAX_RUNTIME_BYTES).await;

    drop(client);
    tokio::time::timeout(Duration::from_secs(2), async {
        while budgets.inbound_transport.available_permits() != MAX_RUNTIME_BYTES
            || stats.client_count() != 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("disconnect must release in-flight transport memory budget");

    finish(stop, &stats, task).await;
    assert_eq!(budgets.inbound.available_permits(), MAX_RUNTIME_BYTES);
    assert_eq!(
        budgets.inbound_transport.available_permits(),
        MAX_RUNTIME_BYTES
    );
}

#[tokio::test]
async fn independent_control_frames_do_not_accumulate_transport_budget() {
    let (stop, stats, url, task) = start(P2pRuntimeOptions::default()).await;
    let budgets = Arc::clone(&stats.state.lock().await.queue_budgets);
    let mut client = connect_async(&url).await.unwrap().0;

    for sequence in 0..20_u8 {
        client
            .send(Message::Ping(vec![sequence].into()))
            .await
            .unwrap();
        client
            .send(Message::Text(
                json!({"route": 5902, "data": {}}).to_string().into(),
            ))
            .await
            .unwrap();
        let response = receive(&mut client, |value| value["route"] == 5902).await;
        assert_eq!(response["code"], WsResponseCode::NOT_IN_RANGE as i32);
        budget_is(&budgets.inbound_transport, MAX_RUNTIME_BYTES).await;
    }
    assert!(
        budgets.inbound_transport.available_permits() > MAX_RUNTIME_BYTES - 4096,
        "control frames without data must not retain the shared read budget"
    );

    drop(client);
    finish(stop, &stats, task).await;
    assert_eq!(
        budgets.inbound_transport.available_permits(),
        MAX_RUNTIME_BYTES
    );
}

#[tokio::test]
async fn concurrent_incomplete_messages_share_the_transport_budget() {
    const AVAILABLE: usize = 64 * 1024;
    let (stop, stats, url, task) = start(P2pRuntimeOptions::default()).await;
    let budgets = Arc::clone(&stats.state.lock().await.queue_budgets);
    let mut clients = Vec::new();

    for _ in 0..2 {
        let (client, _) = connect_async(&url).await.unwrap();
        clients.push(client);
    }
    let reserved = Arc::clone(&budgets.inbound_transport)
        .try_acquire_many_owned((MAX_RUNTIME_BYTES - AVAILABLE) as u32)
        .unwrap();

    for client in &mut clients {
        client
            .send(Message::Frame(Frame::message(
                vec![b'x'; 512 * 1024],
                OpCode::Data(Data::Text),
                false,
            )))
            .await
            .unwrap();
    }

    tokio::time::timeout(Duration::from_secs(2), async {
        while budgets.inbound_transport.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all connections must stop reading at the shared transport limit");

    drop(clients);
    drop(reserved);
    tokio::time::timeout(Duration::from_secs(2), async {
        while budgets.inbound_transport.available_permits() != MAX_RUNTIME_BYTES
            || stats.client_count() != 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("blocked readers must recover and release permits after capacity returns");

    finish(stop, &stats, task).await;
    assert_eq!(budgets.inbound.available_permits(), MAX_RUNTIME_BYTES);
}
