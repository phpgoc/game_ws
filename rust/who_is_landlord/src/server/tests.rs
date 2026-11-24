use super::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::games::who_is_landlord::{
    WhoIsLandlordRoutes, WhoIsLandlordStateEvent, WhoIsLandlordWsCode,
};
use share_type_public::{Routes, WsRequest, WsResponseCode};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct StopOnDrop(ws_common::RuntimeStopHandle);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

async fn send(client: &mut Client, route: i32, data: Value) {
    let frame = serde_json::to_string(&WsRequest { route, data }).unwrap();
    client.send(Message::Text(frame.into())).await.unwrap();
}

async fn receive(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client.next().await.expect("open websocket").unwrap() {
                Message::Text(text) => {
                    let value = serde_json::from_str(&text).unwrap();
                    if predicate(&value) {
                        return value;
                    }
                }
                Message::Ping(data) => client.send(Message::Pong(data)).await.unwrap(),
                other => panic!("unexpected websocket frame: {other:?}"),
            }
        }
    })
    .await
    .expect("protocol response")
}

async fn state(client: &mut Client) -> WhoIsLandlordStateEvent {
    let event = receive(client, |value| {
        value["code"] == WhoIsLandlordWsCode::STATE as i32
    })
    .await;
    serde_json::from_value(event["data"].clone()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_plays_over_websocket_are_rejected_and_the_next_valid_play_still_works() {
    let (stop, signal) = ws_common::runtime_stop_channel();
    let stop = StopOnDrop(stop);
    let (ready, started) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(run_who_is_landlord_runtime_until_stopped_with_ready(
        "127.0.0.1:0".into(),
        signal,
        ready,
    ));
    let stats =
        tokio::task::spawn_blocking(move || started.recv_timeout(Duration::from_secs(5)).unwrap())
            .await
            .unwrap();
    let mut clients = Vec::new();
    for position in 0..3 {
        let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
            .await
            .unwrap();
        send(
            &mut client,
            Routes::JOIN as i32,
            json!({"game_id":12,"password":"invalid-card-test","name":format!("p{position}")}),
        )
        .await;
        let joined = receive(&mut client, |value| value["route"] == Routes::JOIN as i32).await;
        assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
        clients.push(client);
    }
    send(&mut clients[0], Routes::START as i32, json!({})).await;
    let mut initial = Vec::new();
    for client in &mut clients {
        initial.push(state(client).await);
    }
    let position = initial[0].current_position as usize;
    let card = initial[position].hand[0];
    for cards in [
        vec![card, card],
        vec![card, 0],
        vec![card, 55],
        vec![card, i32::MIN],
        vec![card; 19],
    ] {
        send(
            &mut clients[position],
            WhoIsLandlordRoutes::ACTION as i32,
            json!({"action":{"type":"Play","data":{"cards":cards}}}),
        )
        .await;
        let rejected = receive(&mut clients[position], |value| {
            value["route"] == WhoIsLandlordRoutes::ACTION as i32
        })
        .await;
        assert_eq!(rejected["code"], WsResponseCode::NOT_IN_RANGE as i32);
    }
    send(
        &mut clients[position],
        WhoIsLandlordRoutes::ACTION as i32,
        json!({"action":{"type":"Play","data":{"cards":[card]}}}),
    )
    .await;
    let accepted = receive(&mut clients[position], |value| {
        value["route"] == WhoIsLandlordRoutes::ACTION as i32
    })
    .await;
    assert_eq!(accepted["code"], WsResponseCode::OK as i32);
    for (viewer, client) in clients.iter_mut().enumerate() {
        let after = state(client).await;
        assert_eq!(after.current_position as usize, (position + 1) % 3);
        assert_eq!(after.last_play_cards, [card]);
        assert_eq!(after.bomb_count, 0);
        assert_eq!(after.scores, [0, 0, 0]);
        let mut expected = initial[viewer].hand.clone();
        if viewer == position {
            expected.retain(|held| *held != card);
        }
        assert_eq!(after.hand, expected);
    }
    for client in &mut clients {
        client.close(None).await.unwrap();
    }
    stop.0.stop();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
