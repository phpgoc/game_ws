#![cfg(unix)]

use share_type_public::{GameId, Routes};
use std::{
    collections::HashMap,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, oneshot},
};
use ws_common::{
    ClientRequest, Dispatch, GameHandler, GameSettings, RoomService, SessionId, SessionSenders,
    SettingsBuilderResult,
};

#[path = "process_shutdown/startup.rs"]
mod startup;

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Handler(Option<oneshot::Sender<Arc<Mutex<RoomService>>>>);
impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(ws_common::SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 3), HashMap::new())
    }
    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
    fn set_context(&mut self, _: SessionSenders, room: Arc<Mutex<RoomService>>) {
        self.0.take().unwrap().send(room).ok().unwrap();
    }
}

#[tokio::test]
async fn unix_signals_drain_official_tasks_before_the_process_exits() {
    for signal in ["-TERM", "-INT"] {
        let control = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let mut child = ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "official_shutdown_process_helper",
                    "--test-threads=1",
                ])
                .env("WS_COMMON_SIGNAL_CHILD_ADDR", address.to_string())
                .env(
                    "WS_COMMON_SIGNAL_CONTROL_ADDR",
                    control.local_addr().unwrap().to_string(),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), control.accept())
            .await
            .unwrap()
            .unwrap();
        let mut message = [0; 1];
        socket.read_exact(&mut message).await.unwrap();
        assert_eq!(message, [1], "child has a live official settlement");
        let status = Command::new("kill")
            .args([signal, &child.0.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "{signal} must wait for settlement"
        );
        socket.write_all(&[2]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut message))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message, [3], "accepted settlement completed");
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            status.success(),
            "{signal} must exit through the normal runtime path: {status}"
        );
    }
}

#[tokio::test]
#[ignore = "subprocess helper, started by unix_signals_drain_official_tasks_before_the_process_exits"]
async fn official_shutdown_process_helper() {
    let address = std::env::var("WS_COMMON_SIGNAL_CHILD_ADDR").expect("child-only address");
    let control =
        std::env::var("WS_COMMON_SIGNAL_CONTROL_ADDR").expect("child-only control address");
    let (context, room) = oneshot::channel();
    let runtime = tokio::spawn(ws_common::run_room_runtime(
        ws_common::RuntimeConfig {
            service_name: "signal-process-test",
            listen_addr: address,
            idle_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(30),
        },
        Handler(Some(context)),
    ));
    let room = room.await.unwrap();
    let (finished, finalizer) = oneshot::channel();
    let handle = {
        let mut room = room.lock().await;
        room.handle_common_request(1, &ClientRequest { route: Routes::JOIN as i32, data: serde_json::json!({"name":"owner","password":"signal","game_id":GameId::LANDLORD as i32,"session_id":"fixture"}) }, GameId::LANDLORD, || (GameSettings::new(1,3), HashMap::new())).unwrap();
        room.spawn_room_official_match(
            "signal",
            |_, _| async { Some((101, HashMap::new())) },
            move |_| async move {
                finished.send(()).unwrap();
            },
        );
        room.room_official_match("signal").unwrap()
    };
    assert!(handle.spawn_settlement(move |handle| async move {
        handle.wait().await.unwrap();
        let mut socket = TcpStream::connect(control).await.unwrap();
        socket.write_all(&[1]).await.unwrap();
        let mut message = [0; 1];
        socket.read_exact(&mut message).await.unwrap();
        assert_eq!(message, [2]);
        socket.write_all(&[3]).await.unwrap();
    }));
    runtime.await.unwrap().unwrap();
    finalizer.await.unwrap();
}
