#![cfg(unix)]

use futures_util::{SinkExt, StreamExt};
use p2p::config::IceServiceConfig;
use share_type_public::{P2pRoutes, WsP2pJoinRequest, WsRequest, WsResponseCode};
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use turn::client::{Client, ClientConfig};
use util::Conn;

#[path = "process_shutdown/startup.rs"]
mod startup;

#[path = "process_shutdown/relay_limits.rs"]
mod relay_limits;

#[path = "process_shutdown/arguments.rs"]
mod arguments;

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct TestDirectory(PathBuf);
impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "p2p-shutdown-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn unix_signals_stop_p2p_cleanly_with_live_websocket_handshake_and_turn_relay() {
    for signal in ["-TERM", "-INT"] {
        let directory = TestDirectory::new();
        let reserved_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = reserved_tcp.local_addr().unwrap();
        let reserved_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp = reserved_udp.local_addr().unwrap();
        drop((reserved_tcp, reserved_udp));
        let secret = "p2p-process-shutdown-test-secret";
        let realm = "p2p-process-shutdown-test";
        let mut child = ChildGuard(
            Command::new(env!("CARGO_BIN_EXE_p2p"))
                .args(["--host", "127.0.0.1", "--port", &tcp.port().to_string()])
                .env("P2P_TURN_SECRET", secret)
                .env("P2P_TURN_PUBLIC_IP", "127.0.0.1")
                .env("P2P_TURN_BIND_IP", "127.0.0.1")
                .env("P2P_TURN_RELAY_BIND_IP", "127.0.0.1")
                .env("P2P_TURN_PORT", udp.port().to_string())
                .env("P2P_TURN_REALM", realm)
                .env("P2P_TURN_TTL_SECONDS", "600")
                .env("P2P_TURN_RELAY_MIN_PORT", "55000")
                .env("P2P_TURN_RELAY_MAX_PORT", "60000")
                .env(
                    "DATA_DATABASE_URL",
                    format!(
                        "sqlite://{}?mode=rwc",
                        directory.0.join("data.db").display()
                    ),
                )
                .env("DATA_CACHE_TYPE", "memory")
                .env("DATA_AUTO_MIGRATE", "true")
                .env("DATA_MAX_CONNECTIONS", "3")
                .env("DATA_MIN_CONNECTIONS", "1")
                .env("DATA_CONNECT_TIMEOUT_SECS", "5")
                .env("DATA_STATEMENT_TIMEOUT_SECS", "30")
                .env("RUNTIME_DIR", &directory.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let (mut websocket, _) = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "P2P process exited during startup"
                );
                if let Ok(socket) = connect_async(format!("ws://{tcp}")).await {
                    break socket;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let join = WsRequest {
            route: P2pRoutes::JOIN as i32,
            data: WsP2pJoinRequest {
                request_id: None,
                game: "chess".into(),
                room: "shutdown-test".into(),
                name: "owner".into(),
                session_id: None,
            },
        };
        websocket
            .send(Message::Text(serde_json::to_string(&join).unwrap().into()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame = websocket.next().await.unwrap().unwrap();
                if let Message::Text(text) = frame {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if value["route"] == P2pRoutes::JOIN as i32 {
                        let expected = if cfg!(feature = "official") {
                            WsResponseCode::NO_PERMISSION
                        } else {
                            WsResponseCode::JOINED
                        };
                        assert_eq!(value["code"], expected as i32);
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        let pending_handshake = TcpStream::connect(tcp).await.unwrap();
        let ice = IceServiceConfig::new(
            vec![format!("stun:{udp}")],
            vec![format!("turn:{udp}?transport=udp")],
            secret.into(),
            600,
        )
        .unwrap();
        let credentials = ice.issue_event(7, 0).unwrap().ice_servers.remove(1);
        let client = Client::new(ClientConfig {
            stun_serv_addr: udp.to_string(),
            turn_serv_addr: udp.to_string(),
            username: credentials.username.unwrap(),
            password: credentials.credential.unwrap(),
            realm: realm.into(),
            software: "shutdown-test".into(),
            rto_in_ms: 0,
            conn: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            vnet: None,
        })
        .await
        .unwrap();
        client.listen().await.unwrap();
        let relay = tokio::time::timeout(Duration::from_secs(3), client.allocate())
            .await
            .unwrap()
            .unwrap();
        let relay_address = relay.local_addr().unwrap();
        assert!(
            Command::new("kill")
                .args([signal, &child.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("P2P shutdown must cancel pending handshake and close TURN");
        assert!(
            status.success(),
            "{signal} must return through normal cleanup: {status}"
        );
        assert!(TcpListener::bind(tcp).await.is_ok());
        assert!(UdpSocket::bind(udp).await.is_ok());
        assert!(UdpSocket::bind(relay_address).await.is_ok());
        drop((pending_handshake, websocket, relay));
        client.close().await.unwrap();
    }
}
