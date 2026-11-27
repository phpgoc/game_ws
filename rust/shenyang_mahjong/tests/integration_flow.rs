#[cfg(feature = "official")]
use std::time::Instant;
use std::{sync::mpsc::sync_channel, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::WsCode;
use share_type_public::{GameId, Routes, WsResponseCode};
#[cfg(feature = "official")]
use share_type_public::{GameParam, GameParamRange};
use shenyang_mahjong::game::ShenyangMahjongGameHandler;
use tokio_tungstenite::{WebSocketStream, connect_async, tungstenite::Message};
#[cfg(feature = "official")]
use ws_common::{
    ClientRequest, Dispatch, GameState, JoinAuthorization, JoinAuthorizationFuture, RoomService,
    SessionId, SessionSenders, SettingsBuilderResult,
};
use ws_common::{
    GameHandler, RuntimeConfig, run_room_runtime_until_stopped_with_ready, runtime_stop_channel,
};

type Client = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[path = "integration_flow/paused_sync.rs"]
mod paused_sync;

#[cfg(feature = "official")]
struct TestAiShenyangMahjongHandler {
    game: ShenyangMahjongGameHandler,
    members: &'static [&'static str],
}

#[cfg(feature = "official")]
impl Default for TestAiShenyangMahjongHandler {
    fn default() -> Self {
        Self::with_members(&["owner"])
    }
}

#[cfg(feature = "official")]
impl TestAiShenyangMahjongHandler {
    fn with_members(members: &'static [&'static str]) -> Self {
        Self {
            game: ShenyangMahjongGameHandler::default(),
            members,
        }
    }
}

#[cfg(feature = "official")]
impl GameHandler for TestAiShenyangMahjongHandler {
    fn after_common_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: &ClientRequest,
        dispatch: &mut Dispatch,
    ) {
        self.game
            .after_common_request(room_service, session_id, request, dispatch);
    }

    fn authorize_join(&self, join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        let has_active_membership = self.members.contains(&join.name.as_str());
        let user_id = join
            .name
            .bytes()
            .fold(0i32, |id, byte| id.wrapping_add(i32::from(byte)));
        Box::pin(async move {
            JoinAuthorization {
                can_create_room: true,
                can_join_existing_room: true,
                has_active_membership,
                user_id: Some(user_id),
            }
        })
    }

    fn supports_ai_players(&self) -> bool {
        self.game.supports_ai_players()
    }

    fn allows_game_request_while_paused(&self, route: i32) -> bool {
        self.game.allows_game_request_while_paused(route)
    }

    fn build_game_state(&self) -> Box<dyn GameState> {
        self.game.build_game_state()
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        let (mut settings, mut descriptions) = self.game.build_room_settings();
        for (key, default, min, max) in [
            ("play_time", 20, 5, 50),
            ("claim_time", 5, 3, 15),
            ("settlement_time", 5, 2, 20),
        ] {
            settings.values.insert(key.to_owned(), default);
            descriptions.insert(
                key.to_owned(),
                GameParam::Range(GameParamRange { default, min, max }),
            );
        }
        (settings, descriptions)
    }

    fn game_id(&self) -> GameId {
        self.game.game_id()
    }

    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        self.game
            .handle_game_request(room_service, session_id, request)
    }

    fn set_context(
        &mut self,
        senders: SessionSenders,
        room_service: std::sync::Arc<tokio::sync::Mutex<RoomService>>,
    ) {
        self.game.set_context(senders, room_service);
    }
}

async fn close_client(client: &mut Client) {
    client
        .send(Message::Close(None))
        .await
        .expect("send close frame");
}

async fn connect_client(url: &str) -> Client {
    let (ws, _) = connect_async(url).await.expect("connect websocket");
    ws
}

async fn start_test_server_with_handler<H: GameHandler + 'static>(
    service_name: &'static str,
    handler: H,
) -> (String, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (stop_handle, stop_signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(async move {
        let _stop_handle = stop_handle;
        run_room_runtime_until_stopped_with_ready(
            RuntimeConfig {
                service_name,
                listen_addr: "127.0.0.1:0".to_owned(),
                idle_timeout: Duration::from_secs(30),
                heartbeat_interval: Duration::from_secs(30),
            },
            handler,
            stop_signal,
            ready_tx,
        )
        .await
        .map(|_| ())
    });
    // The runtime owns the ephemeral listener before reporting its address.
    // Probing with bind can steal its port and prevent the server from starting.
    let ready = tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(3)))
        .await
        .expect("wait for runtime readiness");
    match ready {
        Ok(stats) => (format!("ws://{}", stats.listen_addr()), server),
        Err(error) => {
            server.abort();
            panic!("{service_name} did not become ready: {error}");
        }
    }
}

#[cfg(not(feature = "official"))]
async fn start_test_server(
    service_name: &'static str,
) -> (String, tokio::task::JoinHandle<anyhow::Result<()>>) {
    start_test_server_with_handler(service_name, ShenyangMahjongGameHandler::default()).await
}

async fn join(client: &mut Client, name: &str, password: &str) -> Value {
    send_request(
        client,
        Routes::JOIN as i32,
        json!({
            "name": name,
            "password": password,
            "game_id": GameId::SHENYANG_MAHJONG as i32,
            "avatar_url": ""
        }),
    )
    .await;
    recv_until(client, "join response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::JOIN as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::JOINED as i64)
    })
    .await
}

fn my_tiles(event: &Value) -> Vec<i32> {
    event["data"]["my_tiles"]
        .as_array()
        .expect("my tiles")
        .iter()
        .map(|tile| tile.as_i64().expect("tile number") as i32)
        .collect()
}

#[cfg(not(feature = "official"))]
fn find_claimable_meld(
    dealer_tiles: &[i32],
    opponent_hands: &[Vec<i32>],
) -> Option<(i32, usize, i32, Vec<i32>)> {
    if let Some(claim) = dealer_tiles.iter().copied().find_map(|tile| {
        opponent_hands.iter().enumerate().find_map(|(index, hand)| {
            (hand.iter().filter(|candidate| **candidate == tile).count() >= 2).then_some((
                tile,
                index + 1,
                4,
                Vec::new(),
            ))
        })
    }) {
        return Some(claim);
    }

    // If this deal has no peng, use a chi from the next seat.  The test still
    // exercises the same claim-window routing and response resolution path.
    let next_hand = opponent_hands.first()?;
    dealer_tiles.iter().copied().find_map(|tile| {
        if !matches!(tile, 1..=9 | 11..=19 | 21..=29) {
            return None;
        }
        [
            [tile - 2, tile - 1],
            [tile - 1, tile + 1],
            [tile + 1, tile + 2],
        ]
        .into_iter()
        .find_map(|consume| {
            consume
                .iter()
                .all(|candidate| candidate / 10 == tile / 10 && next_hand.contains(candidate))
                .then_some((tile, 1, 3, consume.to_vec()))
        })
    })
}

#[cfg(not(feature = "official"))]
#[test]
fn claim_fixture_only_treats_suited_sequences_as_chi() {
    let opponents = [vec![32, 33, 2, 3]];
    assert_eq!(find_claimable_meld(&[31], &opponents), None);
    assert_eq!(
        find_claimable_meld(&[31, 1], &opponents),
        Some((1, 1, 3, vec![2, 3]))
    );
}

async fn recv_json(client: &mut Client, label: &str) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(8), client.next())
            .await
            .unwrap_or_else(|_| panic!("websocket message timeout while waiting for {label}"))
            .expect("websocket frame")
            .expect("websocket frame ok");
        match frame {
            Message::Text(text) => return serde_json::from_str(text.as_ref()).expect("json frame"),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

async fn recv_until<F>(client: &mut Client, label: &str, mut pred: F) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let receive = async {
        let mut recent = Vec::new();
        for _ in 0..100 {
            let value = recv_json(client, label).await;
            if pred(&value) {
                return Ok(value);
            }
            recent.push(value);
            if recent.len() > 8 {
                recent.remove(0);
            }
        }
        Err(recent)
    };
    match tokio::time::timeout(Duration::from_secs(30), receive).await {
        Ok(Ok(value)) => value,
        Ok(Err(recent)) => {
            panic!("expected websocket frame not received for {label}; recent={recent:?}");
        }
        Err(_) => panic!("websocket receive loop exceeded 30 seconds while waiting for {label}"),
    }
}

async fn send_request(client: &mut Client, route: i32, data: Value) {
    client
        .send(Message::Text(
            json!({ "route": route, "data": data }).to_string().into(),
        ))
        .await
        .expect("send request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg(not(feature = "official"))]
async fn shenyang_mahjong_nonofficial_rejects_ai_management() {
    let (url, server) = start_test_server_with_handler(
        "shenyang-mahjong-no-ai-test",
        ShenyangMahjongGameHandler::default(),
    )
    .await;

    let mut owner = connect_client(&url).await;
    let _ = join(&mut owner, "owner", "mahjong-no-ai-room").await;
    for (route, data) in [
        (Routes::ADD_AI, json!({ "count": 1 })),
        (Routes::REMOVE_AI, json!({ "position": 1 })),
    ] {
        send_request(&mut owner, route as i32, data).await;
        let response = recv_until(&mut owner, "AI management rejected", |value| {
            value.get("route").and_then(Value::as_i64) == Some(route as i64)
        })
        .await;
        assert_eq!(
            response.get("code").and_then(Value::as_i64),
            Some(WsResponseCode::NO_PERMISSION as i64)
        );
    }

    server.abort();
}

#[cfg(not(feature = "official"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shenyang_mahjong_four_humans_can_start_and_play_over_ws() {
    let (url, server) = start_test_server("shenyang-mahjong-four-human-test").await;
    let mut a = connect_client(&url).await;
    let mut b = connect_client(&url).await;
    let mut c = connect_client(&url).await;
    let mut d = connect_client(&url).await;
    let room = "shenyang-mahjong-four-human-room";
    let a_join = join(&mut a, "a", room).await;
    let b_join = join(&mut b, "b", room).await;
    let c_join = join(&mut c, "c", room).await;
    let d_join = join(&mut d, "d", room).await;
    assert_eq!(a_join["data"]["self_position"], json!(0));
    assert_eq!(b_join["data"]["self_position"], json!(1));
    assert_eq!(c_join["data"]["self_position"], json!(2));
    assert_eq!(d_join["data"]["self_position"], json!(3));

    send_request(&mut a, Routes::START as i32, json!({})).await;
    recv_until(&mut a, "start ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    let a_deal = recv_until(&mut a, "a deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;
    let b_deal = recv_until(&mut b, "b deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;
    let c_deal = recv_until(&mut c, "c deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;
    let d_deal = recv_until(&mut d, "d deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;
    assert_eq!(my_tiles(&a_deal).len(), 14);
    assert_eq!(my_tiles(&b_deal).len(), 13);
    assert_eq!(my_tiles(&c_deal).len(), 13);
    assert_eq!(my_tiles(&d_deal).len(), 13);
    for deal in [&a_deal, &b_deal, &c_deal, &d_deal] {
        assert_eq!(deal["data"]["dealer_position"], json!(0));
        assert_eq!(deal["data"]["current_position"], json!(0));
        assert!(deal["data"]["wall_count"].as_i64().unwrap_or_default() > 0);
    }

    let b_tile = my_tiles(&b_deal)[0];
    send_request(
        &mut b,
        Routes::PLAY as i32,
        json!({ "action": 2, "tiles": [b_tile], "target_tile": b_tile }),
    )
    .await;
    let response = recv_until(&mut b, "non-current mahjong play rejected", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
    })
    .await;
    assert_eq!(
        response["code"],
        json!(WsResponseCode::NO_PERMISSION as i32)
    );

    send_request(
        &mut a,
        Routes::PLAY as i32,
        json!({ "action": 2, "tiles": [99], "target_tile": 99 }),
    )
    .await;
    let response = recv_until(&mut a, "invalid mahjong tile rejected", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
    })
    .await;
    assert_eq!(
        response["code"],
        json!(WsResponseCode::NO_PERMISSION as i32)
    );

    let discard_tile = my_tiles(&a_deal)[0];
    send_request(
        &mut a,
        Routes::PLAY as i32,
        json!({ "action": 2, "tiles": [discard_tile], "target_tile": discard_tile }),
    )
    .await;
    recv_until(&mut a, "mahjong discard ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;
    let play_event = recv_until(&mut b, "mahjong discard broadcast", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::PLAY as i64)
    })
    .await;
    assert_eq!(play_event["data"]["position"], json!(0));
    assert_eq!(play_event["data"]["action"], json!(2));
    assert_eq!(play_event["data"]["tiles"], json!([discard_tile]));

    // A discard may open a claim window; otherwise the next draw/phase event
    // proves the runtime advanced beyond the discarded action.
    let next_event = recv_until(&mut b, "claim window or next turn", |value| {
        let code = value.get("code").and_then(Value::as_i64);
        code == Some(WsCode::CLAIM_WINDOW as i64)
            || code == Some(WsCode::CHANGE_PHASE as i64)
            || (code == Some(WsCode::PLAY as i64) && value["data"]["action"] == json!(1))
    })
    .await;
    if next_event["code"] == json!(WsCode::PLAY as i32) {
        assert_eq!(next_event["data"]["action"], json!(1));
        assert_eq!(next_event["data"]["position"], json!(1));
    }

    server.abort();
}

#[cfg(not(feature = "official"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shenyang_mahjong_claim_window_routes_meld_and_pass_over_ws() {
    for attempt in 0..20 {
        let (url, server) = start_test_server("shenyang-mahjong-claim-test").await;
        let mut a = connect_client(&url).await;
        let mut b = connect_client(&url).await;
        let mut c = connect_client(&url).await;
        let mut d = connect_client(&url).await;
        let room = format!("shenyang-mahjong-claim-room-{attempt}");
        join(&mut a, "a", &room).await;
        join(&mut b, "b", &room).await;
        join(&mut c, "c", &room).await;
        join(&mut d, "d", &room).await;

        send_request(&mut a, Routes::START as i32, json!({})).await;
        recv_until(&mut a, "start ok", |value| {
            value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
                && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
        })
        .await;
        let a_deal = recv_until(&mut a, "a deal", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
        })
        .await;
        let b_deal = recv_until(&mut b, "b deal", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
        })
        .await;
        let c_deal = recv_until(&mut c, "c deal", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
        })
        .await;
        let d_deal = recv_until(&mut d, "d deal", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
        })
        .await;
        let dealer_tiles = my_tiles(&a_deal);
        let opponent_hands = vec![my_tiles(&b_deal), my_tiles(&c_deal), my_tiles(&d_deal)];
        let Some((claim_tile, claimant_position, claim_action, consume_tiles)) =
            find_claimable_meld(&dealer_tiles, &opponent_hands)
        else {
            server.abort();
            continue;
        };

        send_request(
            &mut a,
            Routes::PLAY as i32,
            json!({ "action": 2, "tiles": [claim_tile], "target_tile": claim_tile }),
        )
        .await;
        recv_until(&mut a, "discard ok", |value| {
            value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
                && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
        })
        .await;
        for client in [&mut b, &mut c, &mut d] {
            recv_until(client, "discard broadcast", |value| {
                value.get("code").and_then(Value::as_i64) == Some(WsCode::PLAY as i64)
                    && value["data"]["action"] == json!(2)
                    && value["data"]["target_tile"] == json!(claim_tile)
            })
            .await;
        }

        let claimant_claim = match claimant_position {
            1 => {
                recv_until(&mut b, "claimant claim window", |value| {
                    value.get("code").and_then(Value::as_i64) == Some(WsCode::CLAIM_WINDOW as i64)
                })
                .await
            }
            2 => {
                recv_until(&mut c, "claimant claim window", |value| {
                    value.get("code").and_then(Value::as_i64) == Some(WsCode::CLAIM_WINDOW as i64)
                })
                .await
            }
            3 => {
                recv_until(&mut d, "claimant claim window", |value| {
                    value.get("code").and_then(Value::as_i64) == Some(WsCode::CLAIM_WINDOW as i64)
                })
                .await
            }
            _ => unreachable!("claimant must be an opponent seat"),
        };
        let claimant_option = &claimant_claim["data"]["options"][0];
        assert_eq!(claimant_option["position"], json!(claimant_position as i32));
        if claim_action == 4 {
            assert_eq!(claimant_option["can_peng"], json!(true));
        } else {
            assert!(
                claimant_option["chi_options"]
                    .as_array()
                    .is_some_and(|options| options
                        .iter()
                        .any(|option| option == &json!(consume_tiles)))
            );
        }

        // The discarder cannot answer its own claim window.
        send_request(
            &mut a,
            Routes::PLAY as i32,
            json!({ "action": claim_action, "tiles": consume_tiles, "target_tile": claim_tile }),
        )
        .await;
        let source_response = recv_until(&mut a, "source peng rejected", |value| {
            value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
        })
        .await;
        assert_eq!(
            source_response["code"],
            json!(WsResponseCode::NO_PERMISSION as i32)
        );

        let mut clients = [&mut a, &mut b, &mut c, &mut d];
        send_request(
            clients[claimant_position],
            Routes::PLAY as i32,
            json!({ "action": claim_action, "tiles": consume_tiles, "target_tile": claim_tile }),
        )
        .await;
        recv_until(clients[claimant_position], "peng response ok", |value| {
            value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
                && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
        })
        .await;

        for (position, client) in clients.iter_mut().enumerate().skip(1) {
            if position == claimant_position {
                continue;
            }
            send_request(
                client,
                Routes::PLAY as i32,
                json!({ "action": 6, "tiles": [], "target_tile": claim_tile }),
            )
            .await;
            let pass_response = recv_until(client, "claim pass response", |value| {
                value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
            })
            .await;
            assert!(matches!(
                pass_response["code"].as_i64(),
                Some(code)
                    if code == WsResponseCode::OK as i64
                        || code == WsResponseCode::NO_PERMISSION as i64
            ));
        }

        let peng_event = recv_until(&mut a, "meld broadcast after claim resolution", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::PLAY as i64)
                && value["data"]["action"] == json!(claim_action)
                && value["data"]["position"] == json!(claimant_position as i32)
        })
        .await;
        assert_eq!(peng_event["data"]["target_tile"], json!(claim_tile));
        assert_eq!(peng_event["data"]["from_position"], json!(0));
        let expected_event_tiles = if claim_action == 4 {
            vec![claim_tile, claim_tile]
        } else {
            consume_tiles
        };
        assert_eq!(peng_event["data"]["tiles"], json!(expected_event_tiles));

        server.abort();
        return;
    }
    panic!("could not produce a claimable meld in 20 four-player deals");
}

#[cfg(not(feature = "official"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shenyang_mahjong_rejoin_receives_play_snapshot_over_ws() {
    let (url, server) = start_test_server("shenyang-mahjong-rejoin-test").await;
    let mut a = connect_client(&url).await;
    let mut b = connect_client(&url).await;
    let mut c = connect_client(&url).await;
    let mut d = connect_client(&url).await;
    let room = "shenyang-mahjong-rejoin-room";
    join(&mut a, "a", room).await;
    join(&mut b, "b", room).await;
    join(&mut c, "c", room).await;
    join(&mut d, "d", room).await;

    send_request(&mut a, Routes::START as i32, json!({})).await;
    recv_until(&mut a, "start ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;
    let a_deal = recv_until(&mut a, "a deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;
    recv_until(&mut d, "d deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;
    let owner_tiles = my_tiles(&a_deal);
    assert_eq!(owner_tiles.len(), 14);

    close_client(&mut d).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut d = connect_client(&url).await;
    let rejoin = join(&mut d, "d", room).await;
    assert_eq!(rejoin["data"]["self_position"], json!(3));
    let snapshot = recv_until(&mut d, "rejoin table snapshot", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::TABLE_SNAPSHOT as i64)
    })
    .await;
    assert_eq!(snapshot["data"]["phase"], json!(1));
    assert_eq!(snapshot["data"]["dealer_position"], json!(0));
    assert_eq!(snapshot["data"]["current_position"], json!(0));
    assert!(snapshot["data"]["wall_count"].as_i64().unwrap_or_default() > 0);
    assert_eq!(my_tiles(&snapshot).len(), 13);
    assert_eq!(snapshot["data"]["claim_window"], Value::Null);
    assert_eq!(
        snapshot["data"]["players"].as_array().map(Vec::len),
        Some(4)
    );

    server.abort();
}

#[cfg(feature = "official")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shenyang_mahjong_last_human_quit_clears_ai_room() {
    let (url, server) = start_test_server_with_handler(
        "shenyang-mahjong-last-human-quit-test",
        TestAiShenyangMahjongHandler::default(),
    )
    .await;

    let mut owner = connect_client(&url).await;
    let room = "shenyang-mahjong-last-human-quit-room";
    let first_join = join(&mut owner, "owner", room).await;
    assert_eq!(first_join["data"]["existing_members"], json!([]));

    send_request(&mut owner, Routes::ADD_AI as i32, json!({ "count": 3 })).await;
    for _ in 0..3 {
        recv_until(&mut owner, "ai join event", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
                && value
                    .get("data")
                    .and_then(|data| data.get("is_ai"))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .await;
    }
    recv_until(&mut owner, "add ai ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::ADD_AI as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(&mut owner, Routes::QUIT as i32, json!({})).await;
    recv_until(&mut owner, "quit ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::QUIT as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    let mut newcomer = connect_client(&url).await;
    let recreated = join(&mut newcomer, "new-owner", room).await;
    assert_eq!(recreated["data"]["self_position"], json!(0));
    assert_eq!(recreated["data"]["existing_members"], json!([]));

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg(feature = "official")]
async fn shenyang_mahjong_nonmember_away_guest_uses_timeout_fallback() {
    let (url, server) = start_test_server_with_handler(
        "shenyang-mahjong-away-test",
        TestAiShenyangMahjongHandler::default(),
    )
    .await;

    let mut guest = connect_client(&url).await;
    let mut owner = connect_client(&url).await;
    let room = "shenyang-mahjong-away-room";
    join(&mut owner, "owner", room).await;
    join(&mut guest, "guest", room).await;

    send_request(&mut owner, Routes::ADD_AI as i32, json!({ "count": 2 })).await;
    for _ in 0..2 {
        recv_until(&mut owner, "ai join event", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
                && value
                    .get("data")
                    .and_then(|data| data.get("is_ai"))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .await;
    }
    recv_until(&mut owner, "add ai ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::ADD_AI as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(
        &mut owner,
        Routes::SETTING as i32,
        json!({
            "current_configs": {
                "play_time": 5,
                "claim_time": 3,
                "settlement_time": 2
            }
        }),
    )
    .await;
    recv_until(&mut owner, "setting ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::SETTING as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    recv_until(&mut owner, "start ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;
    recv_until(&mut guest, "mahjong deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;

    send_request(&mut guest, Routes::AWAY as i32, json!({})).await;
    let away_started = Instant::now();
    let away_event = recv_until(&mut guest, "guest away event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::AWAY as i64)
    })
    .await;
    assert_eq!(away_event["data"]["position"], json!(1));
    assert_eq!(away_event["data"]["is_ai_takeover"], json!(false));

    close_client(&mut owner).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut owner = connect_client(&url).await;
    join(&mut owner, "owner", room).await;
    let away_snapshot = recv_until(&mut owner, "away table snapshot", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::TABLE_SNAPSHOT as i64)
    })
    .await;
    let guest_snapshot = away_snapshot["data"]["players"]
        .as_array()
        .expect("snapshot players")
        .iter()
        .find(|player| player["position"] == json!(1))
        .expect("guest snapshot");
    assert_eq!(guest_snapshot["away"], json!(true));
    assert_eq!(guest_snapshot["is_ai"], json!(false));

    let guest_timeout_play = recv_until(&mut guest, "away guest timeout play", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::PLAY as i64)
            && value
                .get("data")
                .and_then(|data| data.get("position"))
                .and_then(Value::as_i64)
                == Some(1)
            && value
                .get("data")
                .and_then(|data| data.get("action"))
                .and_then(Value::as_i64)
                == Some(2)
    })
    .await;
    assert_eq!(guest_timeout_play["data"]["name"], json!("guest"));
    assert!(away_started.elapsed() >= Duration::from_millis(750));

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg(feature = "official")]
async fn shenyang_mahjong_nonmember_disconnected_guest_uses_timeout_fallback() {
    let (url, server) = start_test_server_with_handler(
        "shenyang-mahjong-disconnected-test",
        TestAiShenyangMahjongHandler::default(),
    )
    .await;

    let mut guest = connect_client(&url).await;
    let mut owner = connect_client(&url).await;
    let room = "shenyang-mahjong-disconnected-room";
    join(&mut owner, "owner", room).await;
    join(&mut guest, "guest", room).await;

    send_request(&mut owner, Routes::ADD_AI as i32, json!({ "count": 2 })).await;
    for _ in 0..2 {
        recv_until(&mut owner, "ai join event", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
                && value
                    .get("data")
                    .and_then(|data| data.get("is_ai"))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .await;
    }
    recv_until(&mut owner, "add ai ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::ADD_AI as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(
        &mut owner,
        Routes::SETTING as i32,
        json!({
            "current_configs": {
                "play_time": 5,
                "claim_time": 3,
                "settlement_time": 2
            }
        }),
    )
    .await;
    recv_until(&mut owner, "setting ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::SETTING as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    recv_until(&mut owner, "start ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;
    recv_until(&mut guest, "mahjong deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;

    let disconnected_started = Instant::now();
    close_client(&mut guest).await;
    let inactive_guest = recv_until(&mut owner, "guest inactive event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
            && value
                .get("data")
                .and_then(|data| data.get("position"))
                .and_then(Value::as_i64)
                == Some(1)
            && value
                .get("data")
                .and_then(|data| data.get("is_active"))
                .and_then(Value::as_bool)
                == Some(false)
    })
    .await;
    assert_eq!(inactive_guest["data"]["name"], json!("guest"));
    assert_eq!(inactive_guest["data"]["is_ai_takeover"], json!(false));

    let disconnected_guest_timeout_play =
        recv_until(&mut owner, "disconnected guest timeout play", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::PLAY as i64)
                && value
                    .get("data")
                    .and_then(|data| data.get("position"))
                    .and_then(Value::as_i64)
                    == Some(1)
                && value
                    .get("data")
                    .and_then(|data| data.get("action"))
                    .and_then(Value::as_i64)
                    == Some(2)
        })
        .await;
    assert_eq!(
        disconnected_guest_timeout_play["data"]["name"],
        json!("guest")
    );
    assert!(disconnected_started.elapsed() >= Duration::from_millis(750));

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg(feature = "official")]
async fn shenyang_mahjong_owner_can_start_with_ai_and_receive_ai_play() {
    let (url, server) = start_test_server_with_handler(
        "shenyang-mahjong-test",
        TestAiShenyangMahjongHandler::default(),
    )
    .await;

    let mut owner = connect_client(&url).await;
    let mut watcher = connect_client(&url).await;
    let room = "shenyang-mahjong-flow-room";
    let join_response = join(&mut owner, "owner", room).await;
    assert_eq!(join_response["data"]["existing_members"], json!([]));

    send_request(&mut owner, Routes::ADD_AI as i32, json!({ "count": 2 })).await;
    let mut joined_ai_positions = Vec::new();
    for _ in 0..2 {
        let join_event = recv_until(&mut owner, "ai join event", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
                && value
                    .get("data")
                    .and_then(|data| data.get("is_ai"))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .await;
        joined_ai_positions.push(
            join_event["data"]["position"]
                .as_i64()
                .expect("ai position") as i32,
        );
    }
    joined_ai_positions.sort_unstable();
    assert_eq!(joined_ai_positions, vec![1, 2]);
    recv_until(&mut owner, "add ai ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::ADD_AI as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;
    join(&mut watcher, "watcher", room).await;

    send_request(
        &mut owner,
        Routes::SETTING as i32,
        json!({
            "current_configs": {
                "play_time": 5,
                "claim_time": 3,
                "settlement_time": 2
            }
        }),
    )
    .await;
    recv_until(&mut owner, "setting ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::SETTING as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    recv_until(&mut owner, "start ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    let deal = recv_until(&mut owner, "mahjong deal", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::DEAL as i64)
    })
    .await;
    let owner_tiles = my_tiles(&deal);
    assert_eq!(owner_tiles.len(), 14);
    assert_eq!(deal["data"]["dealer_position"], json!(0));
    assert_eq!(deal["data"]["current_position"], json!(0));
    assert_eq!(deal["data"]["turn_countdown"], json!(5));

    close_client(&mut owner).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut owner = connect_client(&url).await;
    let rejoin_response = join(&mut owner, "owner", room).await;
    let existing_members = rejoin_response["data"]["existing_members"]
        .as_array()
        .expect("existing members");
    assert_eq!(existing_members.len(), 3);
    assert_eq!(
        existing_members
            .iter()
            .filter(|member| member["is_ai"].as_bool() == Some(true))
            .count(),
        2
    );
    assert!(existing_members.iter().any(|member| {
        member["name"] == json!("watcher")
            && member["is_active"].as_bool() == Some(true)
            && member["is_ai"].as_bool() == Some(false)
    }));
    let snapshot = recv_until(&mut owner, "rejoin table snapshot", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::TABLE_SNAPSHOT as i64)
    })
    .await;
    assert_eq!(my_tiles(&snapshot), owner_tiles);
    assert_eq!(
        snapshot["data"]["players"]
            .as_array()
            .expect("snapshot players")
            .len(),
        4
    );
    assert_eq!(snapshot["data"]["current_position"], json!(0));
    assert_eq!(snapshot["data"]["claim_window"], Value::Null);

    close_client(&mut owner).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut replacement = connect_client(&url).await;
    send_request(
        &mut replacement,
        Routes::JOIN as i32,
        json!({
            "name": "replacement",
            "password": room,
            "game_id": GameId::SHENYANG_MAHJONG as i32,
        }),
    )
    .await;
    let denied = recv_until(&mut replacement, "owner seat is reserved", |value| {
        value["route"] == json!(Routes::JOIN as i32)
    })
    .await;
    assert_eq!(denied["code"], json!(WsResponseCode::NO_PERMISSION as i32));
    close_client(&mut replacement).await;

    let mut owner = connect_client(&url).await;
    let rejoined = join(&mut owner, "owner", room).await;
    assert_eq!(rejoined["data"]["self_position"], json!(0));
    let resumed_snapshot = recv_until(&mut owner, "owner resumes table", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::TABLE_SNAPSHOT as i64)
    })
    .await;
    assert_eq!(my_tiles(&resumed_snapshot), owner_tiles);
    assert_eq!(resumed_snapshot["data"]["current_position"], json!(0));

    let last_drawn_tile = resumed_snapshot["data"]["last_drawn_tile"]
        .as_i64()
        .expect("last drawn tile") as i32;
    assert!(owner_tiles.contains(&last_drawn_tile));

    let discard_tile = owner_tiles[0];
    send_request(
        &mut owner,
        Routes::PLAY as i32,
        json!({
            "action": 2,
            "tiles": [discard_tile],
            "target_tile": discard_tile,
            "from_position": null
        }),
    )
    .await;
    recv_until(&mut owner, "discard ok", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::PLAY as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    let ai_play = recv_until(&mut owner, "ai play event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::PLAY as i64)
            && value
                .get("data")
                .and_then(|data| data.get("position"))
                .and_then(Value::as_i64)
                .is_some_and(|position| position > 0)
            && value
                .get("data")
                .and_then(|data| data.get("action"))
                .and_then(Value::as_i64)
                .is_some()
    })
    .await;
    assert!(ai_play["data"]["wall_count"].as_i64().expect("wall count") > 0);

    server.abort();
}
