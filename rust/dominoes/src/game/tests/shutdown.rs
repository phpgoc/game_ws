use super::DominoesGameHandler;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::{GameId, Routes, WsResponseCode};
use std::{sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use ws_common::{RuntimeConfig, run_room_runtime_until_stopped_with_ready, runtime_stop_channel};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;
const ROOM: &str = "self-hosted-dominoes-shutdown";

async fn request(client: &mut Client, route: Routes, data: Value) -> Value {
    client
        .send(Message::Text(
            json!({"route": route as i32, "data": data})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = client.next().await {
            if let Message::Text(text) = frame.unwrap() {
                let response: Value = serde_json::from_str(&text).unwrap();
                if response["route"] == route as i32 {
                    return response;
                }
            }
        }
        panic!("connection closed before response");
    })
    .await
    .expect("real game request must complete")
}

#[tokio::test]
async fn stopping_self_hosted_runtime_releases_running_dominoes_loop() {
    check_game_loop_shutdown(false).await;
}

#[tokio::test]
async fn cancelling_self_hosted_runtime_releases_running_dominoes_loop() {
    check_game_loop_shutdown(true).await;
}

async fn check_game_loop_shutdown(cancel: bool) {
    let handler = DominoesGameHandler::with_rng_seed(1);
    let states = Arc::clone(&handler.states);
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let mut runtime = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "dominoes-loop-shutdown",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        handler,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let mut clients = Vec::new();
    for position in 0..3 {
        let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
            .await
            .unwrap();
        let response = request(
            &mut client,
            Routes::JOIN,
            json!({
                "name": format!("player-{position}"), "password": ROOM,
                "game_id": GameId::DOMINOES as i32,
            }),
        )
        .await;
        assert_eq!(response["code"], WsResponseCode::JOINED as i32);
        clients.push(client);
    }
    let response = request(&mut clients[0], Routes::START, json!({})).await;
    assert_eq!(response["code"], WsResponseCode::OK as i32);
    let state = states.lock().unwrap().get(ROOM).unwrap().clone();
    let common = Arc::clone(&state.lock().unwrap().base);
    assert!(!common.lock().unwrap().stop_requested);
    assert!(
        Arc::strong_count(&state) >= 4,
        "room, registry, loop and test own live state"
    );

    if cancel {
        runtime.abort();
        assert!(matches!((&mut runtime).await, Err(error) if error.is_cancelled()));
    } else {
        stop.stop();
        tokio::time::timeout(Duration::from_secs(2), &mut runtime)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if states.lock().unwrap().is_empty() && Arc::strong_count(&state) == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real dominoes loop must exit and remove its state without waiting 30 seconds");
    assert!(common.lock().unwrap().stop_requested);
    assert_eq!(stats.client_count().await, 0);
    assert_eq!(
        stats.room_count().await,
        1,
        "snapshot remains available after loop exits"
    );
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}
