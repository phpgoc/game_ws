use super::*;
use futures_util::{SinkExt, StreamExt};
use share_type_public::{GameId, Routes, WsResponseCode};
use tokio_tungstenite::connect_async;

struct Handler;

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(crate::SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (crate::GameSettings::new(1, 4), HashMap::new())
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room.error_response(session, request.route, WsResponseCode::NOT_IN_RANGE)
    }
}

#[tokio::test]
async fn responsive_peer_outlives_idle_timeout_but_silent_peer_expires() {
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let task = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "heartbeat-timing-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(1),
            heartbeat_interval: Duration::from_secs(60),
        },
        Handler,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut responsive, _) = connect_async(&url).await.unwrap();
    let (_silent, _) = connect_async(&url).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.client_count().await != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both WebSocket clients register");

    let end = tokio::time::Instant::now() + Duration::from_millis(2500);
    let mut pings = 0;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(end) => break,
            frame = responsive.next() => match frame {
                Some(Ok(Message::Ping(payload))) => {
                    pings += 1;
                    responsive.send(Message::Pong(payload)).await.unwrap();
                }
                Some(Ok(Message::Pong(_))) => {},
                other => panic!("responsive peer disconnected while answering heartbeats: {other:?}"),
            },
        }
    }
    assert!(
        pings >= 2,
        "server must send more than its initial heartbeat"
    );
    assert_eq!(
        stats.client_count().await,
        1,
        "only the silent peer should expire"
    );

    responsive.send(Message::Text(serde_json::json!({
        "route": Routes::JOIN as i32,
        "data": {"game_id": GameId::LANDLORD, "name":"responsive", "password":"heartbeat-room"},
    }).to_string().into())).await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match responsive.next().await.unwrap().unwrap() {
                Message::Text(text) => {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if value["route"] == Routes::JOIN as i32 {
                        return value;
                    }
                }
                Message::Ping(payload) => responsive.send(Message::Pong(payload)).await.unwrap(),
                _ => {}
            }
        }
    })
    .await
    .expect("responsive peer can still join after multiple idle periods");
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
    stop.stop();
    let stopped = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stopped.client_count().await, 0);
}
