use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio_tungstenite::{WebSocketStream, connect_async, tungstenite::Message};
use ws_common::{SessionId, SessionSenders};

use super::*;

type Client = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Controlled {
    game: DominoesGameHandler,
    context: Option<oneshot::Sender<Arc<AsyncMutex<RoomService>>>>,
}

impl GameHandler for Controlled {
    fn game_id(&self) -> GameId {
        GameId::DOMINOES
    }
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        self.game.build_game_state()
    }
    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        self.game.build_room_settings()
    }
    fn after_common_request(
        &mut self,
        rooms: &mut RoomService,
        session: SessionId,
        request: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        self.game
            .after_common_request(rooms, session, request, dispatch);
    }
    fn handle_game_request(
        &mut self,
        rooms: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        self.game.handle_game_request(rooms, session, request)
    }
    fn set_context(&mut self, _: SessionSenders, rooms: Arc<AsyncMutex<RoomService>>) {
        // Control the zero-to-timeout-commit window without sleeps or wall clock races.
        self.context.take().unwrap().send(rooms).ok().unwrap();
    }
}

async fn send(client: &mut Client, route: i32, data: Value) {
    client
        .send(Message::Text(
            json!({"route": route, "data": data}).to_string().into(),
        ))
        .await
        .unwrap();
}

async fn next(client: &mut Client) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .expect("server must keep responding")
}

async fn barrier(client: &mut Client, id: &str) -> Vec<Value> {
    send(client, 999_999, json!({"request_id": id})).await;
    let mut messages = Vec::new();
    loop {
        let value = next(client).await;
        if value["request_id"] == id {
            assert_eq!(value["route"], 999_999);
            assert_eq!(value["code"], WsResponseCode::NOT_IN_RANGE as i32);
            return messages;
        }
        messages.push(value);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_websockets_reject_expired_actions_without_private_or_public_broadcasts() {
    let game = DominoesGameHandler::default();
    let states = game.states.clone();
    let (context, received) = oneshot::channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let (stop, signal) = ws_common::runtime_stop_channel();
    let server = tokio::spawn(ws_common::run_room_runtime_until_stopped_with_ready(
        ws_common::RuntimeConfig {
            service_name: "dominoes-expired-actions",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(30),
        },
        Controlled {
            game,
            context: Some(context),
        },
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(3)).unwrap()
    })
    .await
    .unwrap();
    let rooms = received.await.unwrap();
    let mut clients = Vec::new();
    for position in 0..3 {
        let mut client = connect_async(format!("ws://{}", stats.listen_addr()))
            .await
            .unwrap()
            .0;
        send(&mut client, Routes::JOIN as i32, json!({
            "name": format!("p{}", position + 1), "password": ROOM, "game_id": GameId::DOMINOES as i32,
        })).await;
        let joined = next(&mut client).await;
        assert_eq!(joined["route"], Routes::JOIN as i32);
        assert_eq!(joined["code"], WsResponseCode::JOINED as i32);
        assert_eq!(joined["data"]["self_position"], position);
        clients.push(client);
    }
    for client in &mut clients {
        barrier(client, "joined").await;
    }
    for (index, action) in [
        Action::SelectStarter,
        Action::Play,
        Action::Draw,
        Action::Pass,
    ]
    .into_iter()
    .enumerate()
    {
        let state = {
            let mut service = rooms.lock().await;
            service.reset_room_common_state_for_new_game(ROOM).unwrap();
            let mut round = round_for(&service, action);
            round.remaining_seconds = 0;
            let game = DominoesGameState::new(round);
            let state = game.inner.clone();
            service.set_room_game_state(ROOM, Box::new(game));
            states.lock().unwrap().insert(ROOM.into(), state.clone());
            state
        };
        let (position, mut pending, before) = {
            let round = state.lock().unwrap();
            (
                round.current_position,
                request(action, &round),
                format!("{round:?}"),
            )
        };
        let id = format!("expired-{index}");
        pending.data["request_id"] = json!(id);
        send(&mut clients[position], pending.route, pending.data.clone()).await;
        let rejected = next(&mut clients[position]).await;
        assert_eq!(rejected["route"], pending.route);
        assert_eq!(rejected["request_id"], id);
        assert_eq!(rejected["code"], WsResponseCode::NO_PERMISSION as i32);
        assert!(rejected.get("data").is_none_or(Value::is_null));
        for client in &mut clients {
            assert!(
                barrier(client, "expired-barrier").await.is_empty(),
                "{action:?}: expired action leaked an event"
            );
        }
        assert_eq!(format!("{:?}", state.lock().unwrap()), before);
        state.lock().unwrap().remaining_seconds = 1;
        let id = format!("live-{index}");
        pending.data["request_id"] = json!(id);
        send(&mut clients[position], pending.route, pending.data).await;
        // Wait for the sender's success before placing barriers on peer sockets.
        let mut actor_events = Vec::new();
        loop {
            let value = next(&mut clients[position]).await;
            if value["request_id"] == id {
                assert_eq!(value["route"], pending.route);
                assert_eq!(value["code"], WsResponseCode::OK as i32);
                break;
            }
            actor_events.push(value);
        }
        let code = match action {
            Action::SelectStarter => share_type_public::DominoesWsCode::STARTER_SELECTED,
            Action::Play => share_type_public::DominoesWsCode::PLAY_TILE,
            Action::Draw => share_type_public::DominoesWsCode::DRAW_TILE,
            Action::Pass => share_type_public::DominoesWsCode::PASS,
        };
        for (seat, client) in clients.iter_mut().enumerate() {
            let mut events = barrier(client, "live-barrier").await;
            if seat == position {
                events.append(&mut actor_events);
            }
            assert!(events.iter().all(|value| value.get("route").is_none()));
            let actions: Vec<_> = events
                .iter()
                .filter(|value| value["code"] == code as i32)
                .collect();
            assert_eq!(actions.len(), 1, "{action:?}: one accepted action per peer");
            assert_eq!(
                actions[0]["data"]["source"],
                share_type_public::DominoesActionSource::Human as i32
            );
            assert_eq!(actions[0]["data"]["position"], position);
        }
    }
    assert_eq!(stats.client_count().await, 3);
    stop.stop();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}
