use super::*;
use crate::{CommonGameState, GameState};
use std::sync::Mutex as StdMutex;
use tokio::sync::oneshot;

struct BrokenDeparture {
    common: Arc<StdMutex<CommonGameState>>,
    during_remove: bool,
}

impl GameState for BrokenDeparture {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.common.clone()
    }
    fn remove_player(&mut self, position: usize) {
        let mut common = self.common.lock().unwrap();
        common.remove_player(position);
        assert!(!self.during_remove, "partial departure failed");
    }
    fn request_stop(&mut self) {
        let mut common = self.common.lock().unwrap();
        common.paused = true;
        panic!("stop callback failed during departure");
    }
}

#[tokio::test]
async fn disband_callback_failure_keeps_actor_and_peer_sockets_usable() {
    assert_departure(share_type_public::Routes::DISBAND, false).await;
}
#[tokio::test]
async fn owner_quit_callback_failure_still_returns_ok_and_notifies_peer() {
    assert_departure(share_type_public::Routes::QUIT, false).await;
}
#[tokio::test]
async fn guest_quit_partial_mutation_retires_room_and_finishes_pending_official_work() {
    assert_departure(share_type_public::Routes::QUIT, true).await;
}

async fn assert_departure(route: share_type_public::Routes, guest_quits: bool) {
    let mut registry = GameRegistry::new();
    registry
        .register(PanickingHandler { during_join: false })
        .unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "departure-failure",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        registry,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut owner, _) = connect_async(&url).await.unwrap();
    let (mut guest, _) = connect_async(&url).await.unwrap();
    let (mut other, _) = connect_async(&url).await.unwrap();
    for (client, name, key) in [
        (&mut owner, "owner", "faulty"),
        (&mut guest, "guest", "faulty"),
        (&mut other, "other", "healthy"),
    ] {
        assert_eq!(request(client, share_type_public::Routes::JOIN as i32, serde_json::json!({ "name": name, "password": key, "game_id": GameId::LANDLORD as i32, "session_id": format!("fixture-{name}") })).await["code"], WsResponseCode::JOINED as i32);
    }
    // 读过先前 JOIN 广播，确保下一条广播就是本次离房的结果。
    request(&mut owner, 5902, serde_json::json!({})).await;
    let (create, creation) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let (settle, settled) = oneshot::channel();
    let common = {
        let mut room = service.lock().await;
        room.spawn_room_official_match(
            "faulty",
            |_, _| async move {
                creation.await.unwrap();
                Some((101, HashMap::new()))
            },
            move |id| async move {
                finish.send(id).unwrap();
            },
        );
        let handle = room.room_official_match("faulty").unwrap();
        assert!(handle.spawn_settlement(move |handle| async move {
            settle.send(handle.wait().await.unwrap().id).unwrap();
        }));
        let common = room.room_common_state("faulty").unwrap();
        common.lock().unwrap().turn_countdown = 30;
        room.set_room_game_state(
            "faulty",
            Box::new(BrokenDeparture {
                common: common.clone(),
                during_remove: guest_quits,
            }),
        );
        common
    };
    let (actor, peer) = if guest_quits {
        (&mut guest, &mut owner)
    } else {
        (&mut owner, &mut guest)
    };
    assert_eq!(
        request(
            actor,
            route as i32,
            serde_json::json!({ "request_id": "departure-1" })
        )
        .await,
        serde_json::json!({ "route": route as i32, "code": WsResponseCode::OK as i32, "request_id": "departure-1" })
    );
    let event = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Message::Text(text) = peer.next().await.unwrap().unwrap() {
                break serde_json::from_str::<Value>(&text).unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert!(event.get("route").is_none());
    assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
    assert_eq!(
        stats.client_count().await,
        3,
        "accepted departure must not close either socket"
    );
    assert!(common.is_poisoned());
    {
        let state = common.lock().unwrap_err().into_inner();
        assert!(state.stop_requested);
        assert!(!state.paused);
        assert_eq!(state.turn_countdown, 0);
    }
    assert!(!service.lock().await.room_exists("faulty"));
    for (client, name, key) in [(actor, "actor", "faulty"), (peer, "peer", "peer-room")] {
        assert_eq!(request(client, share_type_public::Routes::JOIN as i32, serde_json::json!({ "name": name, "password": key, "game_id": GameId::LANDLORD as i32 })).await["code"], WsResponseCode::JOINED as i32);
    }
    assert_eq!(
        request(&mut other, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::NOT_IN_RANGE as i32
    );
    create.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), finished)
            .await
            .unwrap()
            .unwrap(),
        101
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), settled)
            .await
            .unwrap()
            .unwrap(),
        101
    );
    stop.stop();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stats.client_count().await, 0);
}
