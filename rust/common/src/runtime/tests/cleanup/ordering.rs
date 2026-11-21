use super::*;
use crate::{CommonGameState, GameState};
use tokio::sync::Notify;

pub(super) struct ObservedState {
    pub(super) common: Arc<std::sync::Mutex<CommonGameState>>,
    pub(super) stopped: Arc<Notify>,
}

impl GameState for ObservedState {
    fn shared_common_state(&self) -> Arc<std::sync::Mutex<CommonGameState>> {
        Arc::clone(&self.common)
    }

    fn request_stop(&mut self) {
        self.common.lock().unwrap().request_stop();
        self.stopped.notify_one();
    }
}

#[tokio::test]
async fn expired_cleanup_keeps_room_locked_until_disband_is_queued() {
    let service = service_with_owner();
    let stopped = Arc::new(Notify::new());
    let token = {
        let mut room = service.lock().await;
        join(&mut room, 2, "guest");
        let common = room.room_common_state(ROOM).unwrap();
        room.set_room_game_state(
            ROOM,
            Box::new(ObservedState {
                common,
                stopped: Arc::clone(&stopped),
            }),
        );
        room.disconnect_with_cleanup_grace(1).1.unwrap()
    };
    let (sender, mut receiver, _) = session_sender_channel(16);
    let senders = Arc::new(Mutex::new(HashMap::from([(2, sender)])));
    let blocked = senders.lock().await;
    let task = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::clone(&senders),
        token,
        Duration::ZERO,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(1), stopped.notified())
        .await
        .expect("cleanup reached the room mutation");
    assert!(
        service.try_lock().is_err(),
        "new JOIN must wait until the old room's DISBAND is queued",
    );
    drop(blocked);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();

    {
        let mut room = service.lock().await;
        assert!(!room.room_exists(ROOM));
        let joined = room
            .handle_common_request(
                2,
                &ClientRequest {
                    route: share_type_public::Routes::JOIN as i32,
                    data: serde_json::json!({
                        "name": "guest", "password": ROOM,
                        "game_id": GameId::LANDLORD as i32,
                    }),
                },
                GameId::LANDLORD,
                || (GameSettings::new(1, 4), HashMap::new()),
            )
            .unwrap();
        deliver(joined, &senders).await.unwrap();
    }
    let Message::Text(disband) = receiver.recv().await.unwrap() else {
        panic!("text event")
    };
    let disband: Value = serde_json::from_str(&disband).unwrap();
    assert!(disband.get("route").is_none());
    assert_eq!(disband["code"], share_type_public::WsCode::DISBAND as i32);
    let Message::Text(joined) = receiver.recv().await.unwrap() else {
        panic!("text response")
    };
    let joined: Value = serde_json::from_str(&joined).unwrap();
    assert_eq!(joined["route"], share_type_public::Routes::JOIN as i32);
    assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
    assert_eq!(service.lock().await.session_position(2), Some(0));
}

#[tokio::test]
async fn cleanup_rejects_a_full_queue_without_blocking_other_room_members() {
    let service = service_with_owner();
    let token = {
        let mut room = service.lock().await;
        join(&mut room, 2, "slow-guest");
        join(&mut room, 3, "healthy-guest");
        room.disconnect_with_cleanup_grace(1).1.unwrap()
    };
    let (slow, mut slow_receiver, disconnected) = session_sender_channel(1);
    slow.send(Message::Text("already full".into())).unwrap();
    let (healthy, mut healthy_receiver, _) = session_sender_channel(8);
    let senders = Arc::new(Mutex::new(HashMap::from([(2, slow), (3, healthy)])));
    let task = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::clone(&senders),
        token,
        Duration::ZERO,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        *disconnected.borrow(),
        "the full queue disconnects only its client"
    );
    assert_eq!(
        slow_receiver.try_recv().unwrap(),
        Message::Text("already full".into())
    );
    assert!(slow_receiver.try_recv().is_err());
    let Message::Text(text) = healthy_receiver.try_recv().unwrap() else {
        panic!("healthy client receives text event");
    };
    let event: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
    let room = service.try_lock().expect("cleanup releases the room lock");
    assert!(!room.room_exists(ROOM));
    assert_eq!(room.room_key_of(2), None);
    assert_eq!(room.room_key_of(3), None);
}

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send_join(client: &mut Client, name: &str) {
    use futures_util::SinkExt;

    client
        .send(Message::Text(
            serde_json::json!({
                "route": share_type_public::Routes::JOIN as i32,
                "data": {"name": name, "password": ROOM, "game_id": GameId::LANDLORD as i32},
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
}

async fn receive(client: &mut Client) -> Value {
    use futures_util::StreamExt;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match client.next().await.unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(_) | Message::Pong(_) => {}
                frame => panic!("unexpected WebSocket frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("room event arrives")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_rejoin_receives_old_disband_before_the_new_join_response() {
    use crate::runtime::run_room_runtime_until_stopped_with_ready;
    use tokio_tungstenite::connect_async;

    let (stop, signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "cleanup-rejoin-order-test",
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(10),
            heartbeat_interval: Duration::from_secs(30),
        },
        super::super::DefaultHookHandler,
        signal,
        ready_tx,
    ));
    let stats =
        tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut owner, _) = connect_async(&url).await.unwrap();
    let (mut guest, _) = connect_async(&url).await.unwrap();
    send_join(&mut owner, "owner").await;
    assert_eq!(
        receive(&mut owner).await["code"],
        WsResponseCode::JOINED as i32
    );
    send_join(&mut guest, "guest").await;
    assert_eq!(
        receive(&mut guest).await["code"],
        WsResponseCode::JOINED as i32
    );
    let service = Arc::clone(&stats.room_services[0]);
    let stopped = Arc::new(Notify::new());
    let (guest_id, token) = {
        let mut room = service.lock().await;
        let members = room.connected_session_ids(ROOM);
        let owner_id = *members
            .iter()
            .find(|sid| room.session_name(**sid) == "owner")
            .unwrap();
        let guest_id = *members
            .iter()
            .find(|sid| room.session_name(**sid) == "guest")
            .unwrap();
        let common = room.room_common_state(ROOM).unwrap();
        room.set_room_game_state(
            ROOM,
            Box::new(ObservedState {
                common,
                stopped: Arc::clone(&stopped),
            }),
        );
        // Drive expiry directly so the regression need not wait the production
        // 30-second grace period; client requests still use real sockets.
        (
            guest_id,
            room.disconnect_with_cleanup_grace(owner_id).1.unwrap(),
        )
    };
    // Keep the detached owner's transport idle until runtime stop. Closing it
    // here would introduce a second cleanup competing for the deliberately
    // blocked sender lock used to observe the expiry ordering.
    let blocked = stats.senders.lock().await;
    let cleanup = schedule_abandoned_room_cleanup(
        Arc::clone(&service),
        Arc::clone(&stats.senders),
        token,
        Duration::ZERO,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(1), stopped.notified())
        .await
        .unwrap();
    send_join(&mut guest, "guest").await;
    assert!(
        service.try_lock().is_err(),
        "new requests wait for DISBAND enqueue"
    );
    drop(blocked);
    tokio::time::timeout(Duration::from_secs(2), cleanup)
        .await
        .unwrap()
        .unwrap();
    let disband = receive(&mut guest).await;
    assert!(disband.get("route").is_none());
    assert_eq!(disband["code"], share_type_public::WsCode::DISBAND as i32);
    let joined = receive(&mut guest).await;
    assert_eq!(joined["route"], share_type_public::Routes::JOIN as i32);
    assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
    assert_eq!(joined["data"]["self_position"], 0);
    assert_eq!(service.lock().await.session_position(guest_id), Some(0));
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
