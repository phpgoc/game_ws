use super::*;
use std::{
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::oneshot;

struct RecursivePayload {
    dropped: Arc<AtomicUsize>,
    nested: bool,
}

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        self.dropped
            .fetch_add(if self.nested { 100 } else { 1 }, Ordering::SeqCst);
        std::panic::panic_any(Self {
            dropped: self.dropped.clone(),
            nested: true,
        });
    }
}

struct Handler(Arc<AtomicUsize>);

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        if request.route == 5901 {
            std::panic::panic_any(RecursivePayload {
                dropped: self.0.clone(),
                nested: false,
            });
        }
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

#[tokio::test]
async fn recursive_connection_payload_cannot_stop_the_listener_or_skip_accepted_work() {
    const CHILD_ENV: &str = "WS_COMMON_CONNECTION_PAYLOAD_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        // 旧代码可能在递归析构时直接 abort；子进程让故障可报告。
        let output = tokio::task::spawn_blocking(|| Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "runtime::external_tests::failure::connection_payload::recursive_connection_payload_cannot_stop_the_listener_or_skip_accepted_work", "--nocapture"])
            .env(CHILD_ENV, "1").output().unwrap()).await.unwrap();
        let tail = output
            .stderr
            .iter()
            .rev()
            .take(6000)
            .copied()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>();
        assert!(
            output.status.success(),
            "connection payload probe failed: {}",
            String::from_utf8_lossy(&tail)
        );
        return;
    }
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut registry = GameRegistry::new();
    registry.register(Handler(dropped.clone())).unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let (stop, signal) = runtime_stop_channel();
    let (ready, listening) = std::sync::mpsc::sync_channel(1);
    let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "connection-payload",
            listen_addr: "127.0.0.1:0".into(),
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(60),
        },
        registry,
        signal,
        ready,
    ));
    let stats = tokio::task::spawn_blocking(move || {
        listening.recv_timeout(Duration::from_secs(3)).unwrap()
    })
    .await
    .unwrap();
    let url = format!("ws://{}", stats.listen_addr());
    let (mut actor, _) = connect_async(&url).await.unwrap();
    let (mut peer, _) = connect_async(&url).await.unwrap();
    let (mut healthy, _) = connect_async(&url).await.unwrap();
    for (client, name, key) in [
        (&mut actor, "owner", "broken"),
        (&mut peer, "guest", "broken"),
        (&mut healthy, "other", "healthy"),
    ] {
        assert_eq!(request(client, share_type_public::Routes::JOIN as i32, serde_json::json!({"name": name, "password": key, "game_id": GameId::LANDLORD as i32, "session_id": format!("fixture-{name}")})).await["code"], WsResponseCode::JOINED as i32);
    }
    let (release, pending) = oneshot::channel();
    let (finished, finalizer) = oneshot::channel();
    let (settled, settlement) = oneshot::channel();
    let old = {
        let mut room = service.lock().await;
        room.spawn_room_official_match(
            "broken",
            |_, _| async { Some((101, HashMap::new())) },
            move |id| async move {
                finished.send(id).unwrap();
            },
        );
        assert!(
            room.room_official_match("broken")
                .unwrap()
                .spawn_settlement(move |_| async move {
                    pending.await.unwrap();
                    settled.send(()).unwrap();
                })
        );
        room.room_common_state("broken").unwrap()
    };
    actor
        .send(Message::Text(
            serde_json::json!({"route":5901,"data":{}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Message::Text(text) = peer.next().await.unwrap().unwrap() {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event.get("route").is_none() {
                    break event;
                }
            }
        }
    })
    .await
    .expect("the peer receives DISBAND");
    assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
    tokio::time::timeout(Duration::from_secs(3), async {
        while dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "secondary payloads must never be destroyed"
    );
    assert!(
        !server.is_finished(),
        "a connection panic cannot stop the listener"
    );
    assert_eq!(
        request(&mut healthy, 5902, serde_json::json!({})).await["code"],
        WsResponseCode::OK as i32
    );
    assert!(old.lock().unwrap().stop_requested);
    assert!(!service.lock().await.room_exists("broken"));
    assert_eq!(request(&mut peer, share_type_public::Routes::JOIN as i32, serde_json::json!({"name":"new-owner","password":"broken","game_id":GameId::LANDLORD as i32})).await["code"], WsResponseCode::JOINED as i32);
    let (mut newcomer, _) = tokio::time::timeout(Duration::from_secs(3), connect_async(&url))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request(&mut newcomer, share_type_public::Routes::JOIN as i32, serde_json::json!({"name":"newcomer","password":"new-room","game_id":GameId::LANDLORD as i32})).await["code"], WsResponseCode::JOINED as i32);
    stop.stop();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), finalizer)
            .await
            .unwrap()
            .unwrap(),
        101
    );
    assert!(
        !server.is_finished(),
        "shutdown still waits for the accepted settlement"
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    settlement.await.unwrap();
    assert_eq!(stats.client_count().await, 0);
    assert!(TcpStream::connect(stats.listen_addr()).await.is_err());
}
