use super::*;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_tungstenite::connect_async;

struct ContextHandler(Option<oneshot::Sender<Arc<Mutex<RoomService>>>>);

impl GameHandler for ContextHandler {
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }

    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }

    fn set_context(&mut self, _: crate::SessionSenders, room: Arc<Mutex<RoomService>>) {
        self.0.take().unwrap().send(room).ok().unwrap();
    }
}

#[tokio::test]
async fn stop_signals_self_hosted_game_states_even_when_stats_keep_rooms_alive() {
    check_room_shutdown(false, false).await;
}

#[tokio::test]
async fn cancelling_runtime_signals_self_hosted_game_states() {
    check_room_shutdown(true, false).await;
}

#[tokio::test]
async fn stop_releases_self_hosted_cleanup_timer_without_waiting_for_grace_period() {
    check_room_shutdown(false, true).await;
}

#[tokio::test]
async fn cancelling_runtime_releases_self_hosted_cleanup_timer() {
    check_room_shutdown(true, true).await;
}

async fn check_room_shutdown(cancel_runtime: bool, check_timer: bool) {
    let (context, room) = oneshot::channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let (stop, signal) = runtime_stop_channel();
    let mut runtime = tokio::spawn(crate::run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "self-hosted-room-shutdown",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        ContextHandler(Some(context)),
        signal,
        ready,
    ));
    let room = room.await.unwrap();
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
        .await
        .unwrap();
    client.send(Message::Text(serde_json::json!({
        "route": share_type_public::Routes::JOIN as i32,
        "data": {"name": "owner", "password": "self-hosted", "game_id": GameId::LANDLORD as i32}
    }).to_string().into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = client.next().await {
            if let Message::Text(text) = frame.unwrap() {
                let response: Value = serde_json::from_str(&text).unwrap();
                if response["route"] == share_type_public::Routes::JOIN as i32 {
                    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
                    return;
                }
            }
        }
        panic!("connection closed before JOIN response");
    })
    .await
    .expect("owner joins a real self-hosted room");
    let common = room.lock().await.room_common_state("self-hosted").unwrap();
    assert!(!common.lock().unwrap().stop_requested);

    if check_timer {
        client.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            // 清理计时器持有一个 room Arc；连接退出之后它仍在宽限期内。
            while stats.client_count().await != 0 || Arc::strong_count(&room) != 5 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("disconnected self-hosted room has a pending cleanup timer");
    }
    if cancel_runtime {
        runtime.abort();
        assert!(matches!((&mut runtime).await, Err(error) if error.is_cancelled()));
    } else {
        stop.stop();
        tokio::time::timeout(Duration::from_secs(2), &mut runtime)
            .await
            .expect("normal shutdown must not wait for cleanup grace period")
            .unwrap()
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let finished = if check_timer {
                Arc::strong_count(&room) == 2
            } else {
                common.lock().unwrap().stop_requested
            };
            if finished {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown must stop self-hosted states and release cleanup timers");
    assert_eq!(stats.client_count().await, 0);
    assert_eq!(
        stats.room_count().await,
        1,
        "stats retain the stopped room snapshot"
    );
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}
