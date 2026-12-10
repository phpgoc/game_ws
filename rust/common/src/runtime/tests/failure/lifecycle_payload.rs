use super::*;
use crate::{CommonGameState, GameState};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::oneshot;

struct RecursivePayload(Arc<AtomicUsize>);

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(Self(self.0.clone()));
    }
}

struct BrokenLifecycle {
    common: Arc<StdMutex<CommonGameState>>,
    dropped: Arc<AtomicUsize>,
}

impl GameState for BrokenLifecycle {
    fn shared_common_state(&self) -> Arc<StdMutex<CommonGameState>> {
        self.common.clone()
    }
    fn mark_disconnected(&mut self, position: usize) {
        self.common.lock().unwrap().mark_disconnected(position);
        std::panic::panic_any(RecursivePayload(self.dropped.clone()));
    }
    fn remove_player(&mut self, position: usize) {
        self.common.lock().unwrap().remove_player(position);
        std::panic::panic_any(RecursivePayload(self.dropped.clone()));
    }
}

#[tokio::test]
async fn recursive_payloads_keep_peer_sockets_usable_and_finish_accepted_official_work() {
    for disconnect in [true, false] {
        let mut registry = GameRegistry::new();
        registry
            .register(PanickingHandler { during_join: false })
            .unwrap();
        let service = registry.first_slot().unwrap().room_service.clone();
        let (stop, signal) = runtime_stop_channel();
        let (ready, listening) = std::sync::mpsc::sync_channel(1);
        let server = tokio::spawn(crate::run_multi_game_runtime_until_stopped_with_ready(
            RuntimeConfig {
                service_name: "lifecycle-payload",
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
        let (mut owner, _) = connect_async(&url).await.unwrap();
        let (mut guest, _) = connect_async(&url).await.unwrap();
        let (mut other, _) = connect_async(&url).await.unwrap();
        for (client, name, key) in [
            (&mut owner, "owner", "broken"),
            (&mut guest, "guest", "broken"),
            (&mut other, "other", "healthy"),
        ] {
            assert_eq!(request(client, share_type_public::Routes::JOIN as i32, serde_json::json!({"name": name, "password": key, "game_id": GameId::LANDLORD as i32, "session_id": format!("fixture-{name}")})).await["code"], WsResponseCode::JOINED as i32);
        }
        // 排空较早的 JOIN 广播，下一条无 route 事件必须属于本次清理。
        request(&mut owner, 5902, serde_json::json!({})).await;
        let dropped = Arc::new(AtomicUsize::new(0));
        let (release, creation) = oneshot::channel();
        let (finish, finished) = oneshot::channel();
        let (settle, settled) = oneshot::channel();
        let common = {
            let mut room = service.lock().await;
            room.spawn_room_official_match(
                "broken",
                |_, _| async move {
                    creation.await.unwrap();
                    Some((101, HashMap::new()))
                },
                move |id| async move {
                    finish.send(id).unwrap();
                },
            );
            assert!(
                room.room_official_match("broken")
                    .unwrap()
                    .spawn_settlement(move |handle| async move {
                        settle.send(handle.wait().await.unwrap().id).unwrap();
                    })
            );
            let common = room.room_common_state("broken").unwrap();
            common.lock().unwrap().turn_countdown = 30;
            room.set_room_game_state(
                "broken",
                Box::new(BrokenLifecycle {
                    common: common.clone(),
                    dropped: dropped.clone(),
                }),
            );
            common
        };
        let peer = if disconnect {
            owner.close(None).await.unwrap();
            &mut guest
        } else {
            let response = request(
                &mut guest,
                share_type_public::Routes::QUIT as i32,
                serde_json::json!({"request_id": "quit-payload"}),
            )
            .await;
            assert_eq!(
                response,
                serde_json::json!({"route": share_type_public::Routes::QUIT as i32, "code": WsResponseCode::OK as i32, "request_id": "quit-payload"})
            );
            &mut owner
        };
        let event = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Message::Text(text) = peer.next().await.unwrap().unwrap() {
                    break serde_json::from_str::<Value>(&text).unwrap();
                }
            }
        })
        .await
        .expect("peer receives cleanup before any subsequent JOIN");
        assert!(event.get("route").is_none());
        assert_eq!(event["code"], share_type_public::WsCode::DISBAND as i32);
        tokio::time::timeout(Duration::from_secs(3), async {
            while stats.client_count().await != if disconnect { 2 } else { 3 } {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "the recursive secondary payload is never dropped"
        );
        {
            let room = service.lock().await;
            assert!(!room.room_exists("broken"));
            assert!(room.room_exists("healthy"));
            assert!(room.connected_session_ids("broken").is_empty());
        }
        assert!(common.lock().unwrap().stop_requested);
        assert_eq!(common.lock().unwrap().turn_countdown, 0);
        assert!(!server.is_finished());
        assert_eq!(request(peer, share_type_public::Routes::JOIN as i32, serde_json::json!({"name": "reused-owner", "password": "broken", "game_id": GameId::LANDLORD as i32})).await["code"], WsResponseCode::JOINED as i32);
        assert_eq!(
            request(&mut other, 5902, serde_json::json!({})).await["code"],
            WsResponseCode::NOT_IN_RANGE as i32
        );
        release.send(()).unwrap();
        for completed in [finished, settled] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(3), completed)
                    .await
                    .unwrap()
                    .unwrap(),
                101
            );
        }
        stop.stop();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stats.client_count().await, 0);
    }
}
