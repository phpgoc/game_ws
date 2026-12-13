use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::connect_async;

const GRACE: Duration = Duration::from_secs(120);
type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn response(client: &mut Client, route: i32) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["route"] == route {
                    return frame;
                }
            }
        }
    })
    .await
    .expect("client receives its response")
}

async fn send(client: &mut Client, route: i32, data: Value) {
    client
        .send(Message::Text(
            serde_json::json!({"route":route,"data":data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn disconnect_event_contention_is_included_in_the_room_cleanup_grace() {
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "disconnect-cleanup-origin",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(600),
            heartbeat_interval: Duration::from_secs(600),
        },
        super::super::DefaultHookHandler,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let mut owner = connect_async(&url).await.unwrap().0;
    let mut guest = connect_async(&url).await.unwrap().0;
    let mut healthy = connect_async(&url).await.unwrap().0;
    for (client, name, key) in [
        (&mut owner, "owner", ROOM),
        (&mut guest, "guest", ROOM),
        (&mut healthy, "healthy", "healthy"),
    ] {
        send(
            client,
            share_type_public::Routes::JOIN as i32,
            serde_json::json!({
                "name": name, "password":key, "game_id":GameId::LANDLORD as i32,
            }),
        )
        .await;
        assert_eq!(
            response(client, share_type_public::Routes::JOIN as i32).await["code"],
            WsResponseCode::JOINED as i32
        );
    }
    let service = stats.room_services[0].clone();
    let locked = service.lock().await;
    let common = locked.room_common_state(ROOM).unwrap();
    let healthy_identity = locked.room_identity("healthy").unwrap();
    let guest_id = *locked
        .connected_session_ids(ROOM)
        .iter()
        .find(|&&session| locked.session_name(session) == "guest")
        .unwrap();
    owner.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owner transport is removed before room cleanup");
    // 传输已移除后持有发送器锁，让断线登记成功但其通知尚未入队。
    let blocked_senders = stats.senders.lock().await;
    drop(locked);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !common.lock().unwrap().is_disconnected(0) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owner disconnect reaches the room before notification delivery");
    assert!(
        service.try_lock().is_err(),
        "committed notification keeps mutation ordered"
    );
    tokio::time::pause();
    tokio::time::advance(GRACE + Duration::from_secs(1)).await;
    assert!(!common.lock().unwrap().stop_requested);
    drop(blocked_senders);
    // 任务均可运行到下次等待；截止时间已经过去，不能再睡一个完整宽限期。
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::resume();
    let expired = !service.lock().await.room_exists(ROOM);
    if expired {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Message::Text(text) = guest.next().await.unwrap().unwrap() {
                    let event: Value = serde_json::from_str(&text).unwrap();
                    if event["code"] == share_type_public::WsCode::DISBAND as i32 {
                        assert!(event.get("route").is_none());
                        break;
                    }
                }
            }
        })
        .await
        .expect("live guest receives retirement after delayed disconnect notification");
        let room = service.lock().await;
        assert_eq!(room.room_key_of(guest_id), None);
        assert_eq!(room.room_identity("healthy"), Some(healthy_identity));
        assert!(
            !room
                .room_common_state("healthy")
                .unwrap()
                .lock()
                .unwrap()
                .stop_requested
        );
        drop(room);
        send(
            &mut healthy,
            share_type_public::Routes::MESSAGE as i32,
            serde_json::json!({"message":"still available"}),
        )
        .await;
        assert_eq!(
            response(&mut healthy, share_type_public::Routes::MESSAGE as i32).await["code"],
            WsResponseCode::OK as i32
        );
        // 原客人保留 socket，可立即用同名房间建新房。
        send(
            &mut guest,
            share_type_public::Routes::JOIN as i32,
            serde_json::json!({
                "name":"new-owner", "password":ROOM, "game_id":GameId::LANDLORD as i32,
            }),
        )
        .await;
        let joined = response(&mut guest, share_type_public::Routes::JOIN as i32).await;
        assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
        assert_eq!(joined["data"]["self_position"], 0);
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
    assert!(
        expired,
        "disconnect event delivery must not restart the grace period"
    );
    assert!(common.lock().unwrap().stop_requested);
}
