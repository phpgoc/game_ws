use super::duplicate_request_tests::{build_state, wait_until};

#[path = "manual_control_ws_tests.rs"]
mod manual_control_ws_tests;
#[path = "expired_operation_ws_tests.rs"]
mod expired_operation_ws_tests;
use super::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Context = (SessionSenders, Arc<Mutex<RoomService>>);
type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct ControlledHandler {
    inner: LandlordGameHandler,
    context: Option<oneshot::Sender<Context>>,
}

impl GameHandler for ControlledHandler {
    fn authorize_join(
        &self,
        _: &share_type_public::WsJoinRequest,
    ) -> ws_common::JoinAuthorizationFuture {
        Box::pin(async { ws_common::JoinAuthorization::ALLOW_NONMEMBER })
    }
    fn supports_ai_players(&self) -> bool {
        self.inner.supports_ai_players()
    }
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        self.inner.build_game_state()
    }
    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        self.inner.build_room_settings()
    }
    fn game_id(&self) -> GameId {
        self.inner.game_id()
    }
    fn after_common_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        self.inner
            .after_common_request(room, session, request, dispatch);
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        self.inner.handle_game_request(room, session, request)
    }
    fn set_context(&mut self, senders: SessionSenders, room: Arc<Mutex<RoomService>>) {
        self.inner.set_context(senders.clone(), room.clone());
        self.context
            .take()
            .unwrap()
            .send((senders, room))
            .ok()
            .unwrap();
    }
}

async fn send(client: &mut Client, route: i32, data: Value) {
    client
        .send(Message::Text(
            json!({"route":route,"data":data}).to_string().into(),
        ))
        .await
        .unwrap();
}

async fn next(client: &mut Client) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                break serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .expect("WebSocket response")
}

async fn until(client: &mut Client, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let value = next(client).await;
            if predicate(&value) {
                break value;
            }
        }
    })
    .await
    .expect("expected WebSocket event")
}

async fn assert_pair(
    client: &mut Client,
    route: i32,
    code: WsCode,
    first: Value,
    duplicate: Value,
) {
    send(client, route, first.clone()).await;
    send(client, route, duplicate).await;
    let mut responses = Vec::new();
    let mut events = Vec::new();
    while responses.len() < 2 {
        let value = next(client).await;
        if value["route"] == route {
            responses.push(value["code"].clone());
        } else if value["code"] == code as i32 {
            events.push(value);
        }
    }
    assert_eq!(
        responses,
        vec![
            json!(WsResponseCode::OK as i32),
            json!(WsResponseCode::NO_PERMISSION as i32)
        ]
    );
    assert_eq!(
        events.len(),
        1,
        "duplicate must not produce a second broadcast"
    );
    let field = if route == Routes::PLAY as i32 {
        "cards"
    } else {
        "score"
    };
    assert_eq!(events[0]["data"][field], first[field]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_requests_keep_first_pending_action_over_real_websockets() {
    let inner = LandlordGameHandler::default();
    let states = inner.loop_states.clone();
    let (context, received) = oneshot::channel();
    let (ready, ready_result) = std::sync::mpsc::sync_channel(1);
    let (stop, signal) = ws_common::runtime_stop_channel();
    let server = tokio::spawn(ws_common::run_room_runtime_until_stopped_with_ready(
        ws_common::RuntimeConfig {
            service_name: "landlord-pending-action-test",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(30),
        },
        ControlledHandler {
            inner,
            context: Some(context),
        },
        signal,
        ready,
    ));
    let address = ready_result
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .listen_addr();
    let (senders, room) = received.await.unwrap();
    let key = "pending-ws";
    let mut clients = Vec::new();
    for position in 0..3 {
        let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
        send(
            &mut client,
            Routes::JOIN as i32,
            json!({"name":format!("P{position}"),"password":key,"game_id":GameId::LANDLORD as i32}),
        )
        .await;
        let response = until(&mut client, |value| value["route"] == Routes::JOIN as i32).await;
        assert_eq!(response["code"], WsResponseCode::JOINED as i32);
        assert_eq!(response["data"]["self_position"], position);
        clients.push(client);
    }
    // 显式延后后台消费，确定性覆盖“已接受、未处理”的窗口。
    // 网络、请求处理器和后续消费均使用正式实现；鉴权使用本地夹具。
    for phase in [LandlordPhase::CallLandlord, LandlordPhase::Play] {
        let state = {
            let mut service = room.lock().await;
            service.reset_room_common_state_for_new_game(key).unwrap();
            let state = build_state(&mut service, key, phase);
            states.lock().unwrap().insert(key.into(), state.clone());
            state
        };
        let (route, code, first, duplicate, next_action) = if phase == LandlordPhase::Play {
            (
                Routes::PLAY as i32,
                WsCode::PLAY,
                json!({"cards":[3]}),
                json!({"cards":[4]}),
                json!({"cards":[]}),
            )
        } else {
            (
                LandlordRoutes::CALL_LANDLORD as i32,
                WsCode::CALL_LANDLORD,
                json!({"score":1}),
                json!({"score":2}),
                json!({"score":2}),
            )
        };
        assert_pair(&mut clients[0], route, code, first, duplicate).await;
        {
            let game = state.lock().unwrap();
            assert!(game.action_received());
            if phase == LandlordPhase::Play {
                assert_eq!(game.current_play, vec![3]);
            } else {
                assert_eq!(game.call_history, vec![(0, 1)]);
                assert_eq!(game.score, 1);
            }
        }
        let guard = room.lock().await.game_loop_guard(&key).unwrap();
        start_game_loop(
            key.into(),
            state.clone(),
            room.clone(),
            senders.clone(),
            states.clone(),
            guard,
        );
        until(&mut clients[0], |value| {
            value.get("route").is_none()
                && value["code"] == WsCode::CHANGE_DEAL as i32
                && value["data"]["position"] == 1
        })
        .await;
        {
            let game = state.lock().unwrap();
            assert!(!game.action_received());
            if phase == LandlordPhase::Play {
                assert_eq!(game.play_history.last().unwrap().cards, vec![3]);
                assert!(!game.hands[&0].contains(&3));
                assert!(game.hands[&0].contains(&4));
            } else {
                assert_eq!(game.call_history, vec![(0, 1)]);
            }
        }
        send(&mut clients[1], route, next_action).await;
        let response = until(&mut clients[1], |value| value["route"] == route).await;
        assert_eq!(response["code"], WsResponseCode::OK as i32);
        state.lock().unwrap().request_stop();
        wait_until(|| !states.lock().unwrap().contains_key(key)).await;
    }
    stop.stop();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
