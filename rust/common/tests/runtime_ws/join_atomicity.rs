use super::*;
use serde_json::{Value, json};

struct IdentityHandler {
    context: Option<tokio::sync::oneshot::Sender<Arc<tokio::sync::Mutex<RoomService>>>>,
}

impl GameHandler for IdentityHandler {
    fn authorize_join(&self, join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        let authorization = JoinAuthorization {
            can_create_room: true,
            can_join_existing_room: join.session_id != "denied",
            has_active_membership: join.session_id == "member",
            user_id: Some(if join.session_id == "other" { 42 } else { 41 }),
        };
        Box::pin(async move { authorization })
    }

    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> ws_common::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::DOMINOES
    }

    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room.error_response(session, request.route, WsResponseCode::OK)
    }

    fn set_context(
        &mut self,
        _: ws_common::SessionSenders,
        room: Arc<tokio::sync::Mutex<RoomService>>,
    ) {
        self.context.take().unwrap().send(room).ok().unwrap();
    }
}

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn join(client: &mut Client, name: &str, token: &str) -> Value {
    client
        .send(Message::Text(
            json!({
                "route": Routes::JOIN as i32,
                "data": {
                    "name": name, "password": "identity-room",
                    "game_id": GameId::DOMINOES as i32, "session_id": token,
                },
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["route"] == json!(Routes::JOIN as i32) {
                    return value;
                }
            }
        }
    })
    .await
    .expect("JOIN response")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_join_keeps_identity_and_membership_bound_to_the_existing_seat() {
    for (original_token, attempted_name, attempted_token) in [
        ("nonmember", "renamed", "member"),
        ("member", "renamed", "nonmember"),
        ("member", "owner", "denied"),
        ("member", "renamed", "other"),
        ("member", "owner", "other"),
    ] {
        let (context_tx, context_rx) = tokio::sync::oneshot::channel();
        let (stop, signal) = runtime_stop_channel();
        let (ready_tx, ready_rx) = sync_channel(1);
        let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
            RuntimeConfig {
                service_name: "join-atomicity-test",
                listen_addr: "127.0.0.1:0".to_owned(),
                idle_timeout: Duration::from_secs(10),
                heartbeat_interval: Duration::from_secs(30),
            },
            IdentityHandler {
                context: Some(context_tx),
            },
            signal,
            ready_tx,
        ));
        let stats = tokio::task::spawn_blocking(move || {
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        let room = context_rx.await.unwrap();
        let (mut client, _) = connect_async(format!("ws://{}", stats.listen_addr()))
            .await
            .unwrap();
        assert_eq!(
            join(&mut client, "owner", original_token).await["code"],
            json!(WsResponseCode::JOINED as i32)
        );
        let (session, before) = {
            let room = room.lock().await;
            let session = room.connected_session_ids("identity-room")[0];
            (session, room.official_start_identity(session).unwrap())
        };
        let rejected = join(&mut client, attempted_name, attempted_token).await;
        assert_eq!(
            rejected["code"],
            json!(WsResponseCode::NO_PERMISSION as i32)
        );
        {
            let room = room.lock().await;
            assert_eq!(room.official_start_identity(session), Some(before.clone()));
            assert_eq!(
                room.room_position_has_active_membership("identity-room", 0),
                original_token == "member",
                "rejected JOIN must not apply its membership result",
            );
            assert!(room.room_position_has_membership_record("identity-room", 0));
            assert_eq!(room.session_name(session), "owner");
            assert_eq!(room.session_position(session), Some(0));
            assert_eq!(room.room_count(), 1);
        }
        let accepted = join(&mut client, "owner", "member").await;
        assert_eq!(accepted["code"], json!(WsResponseCode::JOINED as i32));
        {
            let room = room.lock().await;
            assert_eq!(room.official_start_identity(session), Some(before));
            assert!(room.room_position_has_active_membership("identity-room", 0));
            assert_eq!(room.connected_session_ids("identity-room"), vec![session]);
        }
        stop.stop();
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
