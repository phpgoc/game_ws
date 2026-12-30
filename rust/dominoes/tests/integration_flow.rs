use std::collections::HashSet;
use std::sync::{Arc, Mutex, mpsc::sync_channel};
use std::time::Duration;

use dominoes::game::DominoesGameHandler;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use share_type_public::{DominoesRoutes, DominoesWsCode, GameId, Routes, WsCode, WsResponseCode};
use tokio_tungstenite::{WebSocketStream, connect_async, tungstenite::Message};
use ws_common::{
    ClientRequest, Dispatch, GameHandler, GameState, JoinAuthorization, JoinAuthorizationFuture,
    RoomService, SessionId, SessionSenders, SettingsBuilderResult,
};
use ws_common::{
    RuntimeConfig, RuntimeStats, run_room_runtime_until_stopped_with_ready, runtime_stop_channel,
};

type Client = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[path = "integration_flow/match_rejoin.rs"]
mod match_rejoin;

#[path = "integration_flow/lifecycle.rs"]
mod lifecycle;

#[cfg(not(feature = "official"))]
#[path = "integration_flow/settings.rs"]
mod settings;

#[cfg(feature = "official")]
#[path = "integration_flow/membership.rs"]
mod membership;

#[derive(Default)]
struct TestAiDominoesHandler {
    game: DominoesGameHandler,
    active_membership: Arc<Mutex<HashSet<i32>>>,
}

fn test_user_id(name: &str) -> i32 {
    name.bytes()
        .fold(0i32, |id, byte| id.wrapping_add(i32::from(byte)))
}

impl GameHandler for TestAiDominoesHandler {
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
        let active_membership = Arc::clone(&self.active_membership);
        let user_id = test_user_id(&join.name);
        Box::pin(async move {
            let has_active_membership = active_membership
                .lock()
                .expect("test membership lock")
                .contains(&user_id);
            JoinAuthorization {
                can_create_room: true,
                can_join_existing_room: true,
                has_active_membership,
                user_id: Some(user_id),
            }
        })
    }

    fn requires_start_membership_refresh(&self) -> bool {
        cfg!(feature = "official")
    }

    fn refresh_start_membership(
        &self,
        identity: ws_common::OfficialStartIdentity,
    ) -> ws_common::StartAuthorizationFuture {
        let active_membership = Arc::clone(&self.active_membership);
        Box::pin(async move {
            let active = !identity.session_id.is_empty()
                && active_membership
                    .lock()
                    .expect("test membership lock")
                    .contains(&identity.user_id);
            JoinAuthorization {
                user_id: Some(identity.user_id),
                can_create_room: active,
                has_active_membership: active,
                ..JoinAuthorization::ALLOW_NONMEMBER
            }
        })
    }

    fn supports_ai_players(&self) -> bool {
        self.game.supports_ai_players()
    }

    fn build_game_state(&self) -> Box<dyn GameState> {
        self.game.build_game_state()
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        self.game.build_room_settings()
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

fn test_handler() -> impl ws_common::GameHandler {
    test_handler_with_members(None, &["owner", "player-0"])
}

fn test_handler_with_rng_seed(seed: u64) -> impl ws_common::GameHandler {
    test_handler_with_members(Some(seed), &["P0"])
}

fn test_handler_with_members(
    seed: Option<u64>,
    members: &'static [&'static str],
) -> impl ws_common::GameHandler {
    test_handler_with_membership_state(seed, members).0
}

fn test_handler_with_membership_state(
    seed: Option<u64>,
    members: &[&str],
) -> (TestAiDominoesHandler, Arc<Mutex<HashSet<i32>>>) {
    let active_membership = Arc::new(Mutex::new(
        members.iter().map(|name| test_user_id(name)).collect(),
    ));
    let handler = TestAiDominoesHandler {
        game: seed
            .map(DominoesGameHandler::with_rng_seed)
            .unwrap_or_default(),
        active_membership: Arc::clone(&active_membership),
    };
    (handler, active_membership)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_players_can_start_and_place_the_opening_tile() {
    let (server, url, _stop_handle) =
        start_server("dominoes-integration-test", test_handler()).await;
    let mut owner = connect_client(&url).await;
    let mut second = connect_client(&url).await;
    let mut third = connect_client(&url).await;
    let room = "dominoes-three-player-room";
    join(&mut owner, "owner", room).await;
    join(&mut second, "second", room).await;
    join(&mut third, "third", room).await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    select_starter(&mut owner, 0).await;
    select_starter(&mut second, 1).await;
    select_starter(&mut third, 2).await;
    let owner_start = recv_start_bundle(&mut owner, 0).await;
    let second_start = recv_start_bundle(&mut second, 1).await;
    let third_start = recv_start_bundle(&mut third, 2).await;
    let starter = owner_start.starter_position;
    assert_eq!(second_start.starter_position, starter);
    assert_eq!(third_start.starter_position, starter);
    assert_eq!(owner_start.hand.len(), 5);
    assert_eq!(second_start.hand.len(), 5);
    assert_eq!(third_start.hand.len(), 5);

    let (client, hand) = match starter {
        0 => (&mut owner, &owner_start.hand),
        1 => (&mut second, &second_start.hand),
        2 => (&mut third, &third_start.hand),
        other => panic!("unexpected starter position {other}"),
    };
    let tile_id = hand[0]["id"].as_i64().expect("tile id") as i32;
    send_request(
        client,
        DominoesRoutes::PLAY_TILE as i32,
        json!({ "tile_id": tile_id, "endpoint_id": null }),
    )
    .await;
    let play = recv_until(client, "opening play event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(DominoesWsCode::PLAY_TILE as i64)
    })
    .await;
    assert_eq!(play["data"]["position"], json!(starter));
    assert_eq!(play["data"]["placement"]["tile"]["id"], json!(tile_id));
    let response = recv_until(client, "opening play response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(DominoesRoutes::PLAY_TILE as i64)
    })
    .await;
    assert_eq!(
        response.get("code").and_then(Value::as_i64),
        Some(WsResponseCode::OK as i64)
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnected_player_does_not_satisfy_start_minimum_until_reconnected() {
    let (server, url, _stop_handle) =
        start_server("dominoes-disconnected-start-limit", test_handler()).await;
    let room = "dominoes-disconnected-start-room";
    let mut owner = connect_client(&url).await;
    let mut second = connect_client(&url).await;
    let mut third = connect_client(&url).await;
    join(&mut owner, "owner", room).await;
    join(&mut second, "second", room).await;
    join(&mut third, "third", room).await;

    third.close(None).await.expect("disconnect third player");
    recv_until(&mut owner, "third player disconnected", |value| {
        value["code"] == json!(WsCode::JOIN as i32)
            && value["data"]["position"] == json!(2)
            && value["data"]["is_active"] == json!(false)
    })
    .await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    let rejected = recv_until(&mut owner, "start with disconnected player", |value| {
        value["route"] == json!(Routes::START as i32)
    })
    .await;
    assert_eq!(rejected["code"], json!(WsResponseCode::NOT_IN_RANGE as i32));

    let mut reconnected = connect_client(&url).await;
    join(&mut reconnected, "third", room).await;
    send_request(&mut owner, Routes::START as i32, json!({})).await;
    let started = recv_until(&mut owner, "start after player reconnected", |value| {
        value["route"] == json!(Routes::START as i32)
    })
    .await;
    assert_eq!(started["code"], json!(WsResponseCode::OK as i32));

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_players_receive_distinct_private_hands_at_round_start() {
    let (server, url, _stop_handle) =
        start_server("dominoes-four-player-start-test", test_handler()).await;
    let mut clients = [
        connect_client(&url).await,
        connect_client(&url).await,
        connect_client(&url).await,
        connect_client(&url).await,
    ];
    let room = "dominoes-four-player-room";
    for (position, client) in clients.iter_mut().enumerate() {
        join(client, &format!("player-{position}"), room).await;
    }

    send_request(&mut clients[0], Routes::START as i32, json!({})).await;
    for (position, client) in clients.iter_mut().enumerate() {
        select_starter(client, position as i32).await;
    }
    let mut dealt_tile_ids = std::collections::HashSet::new();
    for (position, client) in clients.iter_mut().enumerate() {
        let start = recv_start_bundle(client, position as i32).await;
        assert_eq!(start.hand.len(), 5);
        for tile in start.hand {
            assert!(
                dealt_tile_ids.insert(tile["id"].as_i64().expect("tile id")),
                "tile was dealt to more than one private hand"
            );
        }
    }
    assert_eq!(dealt_tile_ids.len(), 20);

    server.abort();
}

async fn start_server<H>(
    service_name: &'static str,
    handler: H,
) -> (
    tokio::task::JoinHandle<anyhow::Result<RuntimeStats>>,
    String,
    ws_common::RuntimeStopHandle,
)
where
    H: ws_common::GameHandler,
{
    let (stop_handle, stop_signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let server = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name,
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(30),
        },
        handler,
        stop_signal,
        ready_tx,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("dominoes runtime readiness")
    })
    .await
    .expect("read dominoes runtime readiness");
    let url = format!("ws://{}", stats.listen_addr());
    (server, url, stop_handle)
}

#[cfg(feature = "official")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ai_seats_can_reach_and_drop_below_the_three_player_start_limit() {
    let (server, url, _stop_handle) = start_server("dominoes-ai-seat-test", test_handler()).await;

    let mut owner = connect_client(&url).await;
    join(&mut owner, "owner", "dominoes-ai-seat-room").await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    let too_few = recv_until(&mut owner, "one-player start response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
    })
    .await;
    assert_eq!(too_few["code"], json!(WsResponseCode::NOT_IN_RANGE as i32));

    send_request(&mut owner, Routes::ADD_AI as i32, json!({ "count": 2 })).await;
    let mut ai_names = Vec::new();
    for expected_position in 1..=2 {
        let joined = recv_until(&mut owner, "AI join event", |value| {
            value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
                && value["data"]["is_ai"] == json!(true)
        })
        .await;
        assert_eq!(joined["data"]["position"], json!(expected_position));
        ai_names.push(joined["data"]["name"].clone());
    }
    let added = recv_until(&mut owner, "add AI response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::ADD_AI as i64)
    })
    .await;
    assert_eq!(added["code"], json!(WsResponseCode::OK as i32));

    send_request(
        &mut owner,
        Routes::REMOVE_AI as i32,
        json!({ "position": 2 }),
    )
    .await;
    let removed = recv_until(&mut owner, "AI quit event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::QUIT as i64)
            && value["data"]["name"] == ai_names[1]
    })
    .await;
    assert_eq!(removed["data"]["name"], ai_names[1]);
    let removed_response = recv_until(&mut owner, "remove AI response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::REMOVE_AI as i64)
    })
    .await;
    assert_eq!(removed_response["code"], json!(WsResponseCode::OK as i32));

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    let below_limit = recv_until(&mut owner, "two-player start response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::START as i64)
    })
    .await;
    assert_eq!(
        below_limit["code"],
        json!(WsResponseCode::NOT_IN_RANGE as i32)
    );

    send_request(&mut owner, Routes::ADD_AI as i32, json!({ "count": 1 })).await;
    recv_until(&mut owner, "replacement AI join event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
            && value["data"]["is_ai"] == json!(true)
    })
    .await;
    recv_until(&mut owner, "replacement AI response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::ADD_AI as i64)
    })
    .await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    select_starter(&mut owner, 0).await;
    let started = recv_start_bundle(&mut owner, 0).await;
    assert_eq!(started.hand.len(), 5);

    server.abort();
}

#[cfg(feature = "official")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn official_room_replays_a_round_and_reaches_the_next_phase() {
    let (server, url, _stop_handle) =
        start_server("dominoes-round-flow-test", test_handler()).await;

    let mut owner = connect_client(&url).await;
    let room = "dominoes-round-flow-room";
    join(&mut owner, "owner", room).await;

    send_request(&mut owner, Routes::ADD_AI as i32, json!({ "count": 2 })).await;
    recv_until(&mut owner, "first AI join event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
            && value["data"]["is_ai"] == json!(true)
    })
    .await;
    recv_until(&mut owner, "second AI join event", |value| {
        value.get("code").and_then(Value::as_i64) == Some(WsCode::JOIN as i64)
            && value["data"]["is_ai"] == json!(true)
    })
    .await;
    recv_until(&mut owner, "add AI response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::ADD_AI as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(
        &mut owner,
        Routes::SETTING as i32,
        json!({
            "current_configs": {
                "rule": 0,
                "no_playable_tiles": 2,
                "target_score": 0,
                "settlement_time": 1
            }
        }),
    )
    .await;
    recv_until(&mut owner, "dominoes setting response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::SETTING as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::OK as i64)
    })
    .await;

    send_request(&mut owner, Routes::START as i32, json!({})).await;
    select_starter(&mut owner, 0).await;
    let mut round = recv_start_bundle(&mut owner, 0).await;
    let mut rounds_seen = 1;
    let mut plays_seen = 0;
    let mut passes_seen = 0;
    let mut draws_seen = 0;
    let mut round_over_seen = false;
    let mut game_over_seen = false;

    for _ in 0..120 {
        if round.starter_position == 0 {
            let legal = round.hand_state["legal_plays"]
                .as_array()
                .expect("legal plays array");
            if let Some(play) = legal.first() {
                send_request(
                    &mut owner,
                    DominoesRoutes::PLAY_TILE as i32,
                    json!({
                        "tile_id": play["tile_id"],
                        "endpoint_id": play["endpoint_id"]
                    }),
                )
                .await;
                let action = recv_until_action_response(
                    &mut owner,
                    DominoesRoutes::PLAY_TILE as i32,
                    &mut plays_seen,
                    &mut draws_seen,
                    &mut passes_seen,
                    &mut round_over_seen,
                    &mut game_over_seen,
                )
                .await;
                assert_eq!(action, WsResponseCode::OK as i32);
            }
        }

        if game_over_seen {
            break;
        }
        let next_turn = recv_owner_turn_or_round_end(
            &mut owner,
            &mut plays_seen,
            &mut draws_seen,
            &mut passes_seen,
            &mut game_over_seen,
        )
        .await;
        match next_turn {
            Some(next_turn) => round = next_turn,
            None if game_over_seen => break,
            None => {
                round_over_seen = true;
                match recv_until_round_transition(&mut owner).await {
                    RoundTransition::NextRound(next_round) => {
                        rounds_seen += 1;
                        round = next_round;
                    }
                    RoundTransition::GameOver => {
                        game_over_seen = true;
                        break;
                    }
                }
            }
        }
    }

    assert!(plays_seen > 0, "the room never accepted a play");
    assert_eq!(draws_seen, 0, "pass-without-draw emitted a draw event");
    assert!(
        round_over_seen || game_over_seen,
        "the round never reached settlement"
    );
    assert!(rounds_seen >= 1);
    server.abort();
}

enum RoundTransition {
    NextRound(StartBundle),
    GameOver,
}

async fn recv_until_action_response(
    client: &mut Client,
    route: i32,
    plays_seen: &mut usize,
    draws_seen: &mut usize,
    passes_seen: &mut usize,
    round_over_seen: &mut bool,
    game_over_seen: &mut bool,
) -> i32 {
    loop {
        let value = recv_json(client, "dominoes action response").await;
        match value.get("code").and_then(Value::as_i64) {
            Some(code) if code == DominoesWsCode::PLAY_TILE as i64 => *plays_seen += 1,
            Some(code) if code == DominoesWsCode::DRAW_TILE as i64 => *draws_seen += 1,
            Some(code) if code == DominoesWsCode::PASS as i64 => *passes_seen += 1,
            Some(code) if code == DominoesWsCode::ROUND_OVER as i64 => *round_over_seen = true,
            Some(code) if code == DominoesWsCode::GAME_OVER as i64 => *game_over_seen = true,
            _ => {}
        }
        if value.get("route").and_then(Value::as_i64) == Some(route as i64) {
            return value["code"].as_i64().expect("response code") as i32;
        }
    }
}

async fn recv_owner_turn_or_round_end(
    client: &mut Client,
    plays_seen: &mut usize,
    draws_seen: &mut usize,
    passes_seen: &mut usize,
    game_over_seen: &mut bool,
) -> Option<StartBundle> {
    let mut current_position = None;
    let mut snapshot = None;
    let mut hand_state = None;
    loop {
        let value = recv_json(client, "owner turn or round end").await;
        match value.get("code").and_then(Value::as_i64) {
            Some(code) if code == DominoesWsCode::PLAY_TILE as i64 => *plays_seen += 1,
            Some(code) if code == DominoesWsCode::DRAW_TILE as i64 => *draws_seen += 1,
            Some(code) if code == DominoesWsCode::PASS as i64 => *passes_seen += 1,
            Some(code) if code == DominoesWsCode::ROUND_OVER as i64 => return None,
            Some(code) if code == DominoesWsCode::GAME_OVER as i64 => {
                *game_over_seen = true;
                return None;
            }
            Some(code) if code == DominoesWsCode::TABLE_SNAPSHOT as i64 => {
                current_position = value["data"]["current_position"].as_i64();
                snapshot = Some(value["data"].clone());
                hand_state = None;
            }
            Some(code) if code == DominoesWsCode::HAND_STATE as i64 => {
                hand_state = Some(value["data"].clone());
            }
            _ => {}
        }
        if let (Some(0), Some(hand_state)) = (current_position, hand_state.take()) {
            assert_hand_state_matches_snapshot(
                snapshot.as_ref().expect("owner snapshot"),
                &hand_state,
                0,
            );
            return Some(StartBundle {
                starter_position: 0,
                hand: Vec::new(),
                hand_state,
            });
        }
    }
}

async fn recv_until_round_transition(client: &mut Client) -> RoundTransition {
    let mut starter_position = None;
    let mut snapshot = None;
    let mut hand_state = None;
    loop {
        let value = recv_json(client, "round transition").await;
        match value.get("code").and_then(Value::as_i64) {
            Some(code) if code == DominoesWsCode::GAME_OVER as i64 => {
                return RoundTransition::GameOver;
            }
            Some(code) if code == DominoesWsCode::ROUND_START as i64 => {
                starter_position = value["data"]["starter_position"].as_i64();
            }
            Some(code) if code == DominoesWsCode::TABLE_SNAPSHOT as i64 => {
                snapshot = Some(value["data"].clone());
                hand_state = None;
            }
            Some(code) if code == DominoesWsCode::HAND_STATE as i64 => {
                hand_state = Some(value["data"].clone());
            }
            _ => {}
        }
        if let (Some(starter_position), Some(hand_state)) = (starter_position, hand_state.take()) {
            assert_hand_state_matches_snapshot(
                snapshot.as_ref().expect("next round snapshot"),
                &hand_state,
                0,
            );
            return RoundTransition::NextRound(StartBundle {
                starter_position: starter_position as i32,
                hand: Vec::new(),
                hand_state,
            });
        }
    }
}

struct StartBundle {
    starter_position: i32,
    hand: Vec<Value>,
    hand_state: Value,
}

async fn recv_start_bundle(client: &mut Client, expected_position: i32) -> StartBundle {
    let mut starter_position = None;
    let mut hand = None;
    let mut snapshot = None;
    let mut hand_state = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let value = recv_json(client, "round start bundle").await;
        if value.get("code").and_then(Value::as_i64) == Some(DominoesWsCode::ROUND_START as i64) {
            starter_position = value["data"]["starter_position"]
                .as_i64()
                .map(|position| position as i32);
        }
        if value.get("code").and_then(Value::as_i64) == Some(DominoesWsCode::DEAL as i64) {
            assert_eq!(
                value["data"]["position"],
                json!(expected_position),
                "private deal was sent for the wrong seat"
            );
            hand = value["data"]["hand"].as_array().cloned();
        }
        if value.get("code").and_then(Value::as_i64) == Some(DominoesWsCode::HAND_STATE as i64) {
            hand_state = Some(value["data"].clone());
        }
        if value.get("code").and_then(Value::as_i64) == Some(DominoesWsCode::TABLE_SNAPSHOT as i64)
        {
            snapshot = Some(value["data"].clone());
        }
        if let (Some(starter_position), Some(hand), Some(hand_state)) =
            (starter_position, hand.clone(), hand_state.clone())
        {
            let dealt_tile_ids = tile_ids(&hand);
            let private_tile_ids = tile_ids(
                hand_state["hand"]
                    .as_array()
                    .expect("private hand state array"),
            );
            assert_eq!(
                private_tile_ids, dealt_tile_ids,
                "private hand state does not match the dealt hand for seat {expected_position}"
            );
            assert_hand_state_matches_snapshot(
                snapshot.as_ref().expect("round start snapshot"),
                &hand_state,
                expected_position,
            );
            return StartBundle {
                starter_position,
                hand,
                hand_state,
            };
        }
    }
    panic!("did not receive complete start bundle");
}

fn tile_ids(tiles: &[Value]) -> Vec<i64> {
    let mut ids = tiles
        .iter()
        .map(|tile| tile["id"].as_i64().expect("tile id"))
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

fn assert_hand_state_matches_snapshot(
    snapshot: &Value,
    hand_state: &Value,
    expected_position: i32,
) {
    let hand = hand_state["hand"].as_array().expect("hand array");
    let owner = snapshot["players"]
        .as_array()
        .and_then(|players| {
            players
                .iter()
                .find(|player| player["position"] == json!(expected_position))
        })
        .expect("player state");
    assert_eq!(
        hand.len() as i64,
        owner["hand_count"].as_i64().expect("owner hand count")
    );

    let tile_ids = hand
        .iter()
        .filter_map(|tile| tile["id"].as_i64())
        .collect::<std::collections::HashSet<_>>();
    for legal in hand_state["legal_plays"]
        .as_array()
        .expect("legal plays array")
    {
        assert!(
            tile_ids.contains(&legal["tile_id"].as_i64().expect("legal tile id")),
            "server advertised a legal tile outside the private hand"
        );
    }
    if !hand_state["legal_plays"]
        .as_array()
        .expect("legal plays array")
        .is_empty()
    {
        assert!(!hand_state["can_draw"].as_bool().unwrap_or(false));
        assert!(!hand_state["can_pass"].as_bool().unwrap_or(false));
    }
}

async fn join(client: &mut Client, name: &str, room: &str) -> Value {
    send_request(
        client,
        Routes::JOIN as i32,
        json!({
            "name": name,
            "password": room,
            "game_id": GameId::DOMINOES as i32,
            "avatar_url": "",
            "session_id": format!("test-session-{name}")
        }),
    )
    .await;
    recv_until(client, "join response", |value| {
        value.get("route").and_then(Value::as_i64) == Some(Routes::JOIN as i64)
            && value.get("code").and_then(Value::as_i64) == Some(WsResponseCode::JOINED as i64)
    })
    .await
}

async fn connect_client(url: &str) -> Client {
    connect_async(url).await.expect("connect websocket").0
}

async fn recv_json(client: &mut Client, label: &str) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap_or_else(|_| panic!("websocket timeout while waiting for {label}"))
            .expect("websocket frame")
            .expect("websocket frame ok");
        match frame {
            Message::Text(text) => return serde_json::from_str(text.as_ref()).expect("json frame"),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected websocket frame: {other:?}"),
        }
    }
}

async fn recv_until<F>(client: &mut Client, label: &str, mut predicate: F) -> Value
where
    F: FnMut(&Value) -> bool,
{
    for _ in 0..40 {
        let value = recv_json(client, label).await;
        if predicate(&value) {
            return value;
        }
    }
    panic!("expected websocket frame not received for {label}");
}

async fn send_request(client: &mut Client, route: i32, data: Value) {
    client
        .send(Message::Text(
            json!({ "route": route, "data": data }).to_string().into(),
        ))
        .await
        .expect("send websocket request");
}

async fn select_starter(client: &mut Client, slot_index: i32) {
    // 不同 WebSocket 的请求到达顺序不保证一致，必须等待本座位的选牌窗口。
    recv_until(client, "starter selection turn", |value| {
        value.get("code").and_then(Value::as_i64) == Some(DominoesWsCode::STARTER_SELECTION as i64)
            && value["data"]["selector_position"] == json!(slot_index)
    })
    .await;
    send_request(
        client,
        DominoesRoutes::SELECT_STARTER as i32,
        json!({ "slot_index": slot_index }),
    )
    .await;
}
