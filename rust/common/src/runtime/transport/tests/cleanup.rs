use super::*;
use crate::runtime::{
    ConnectionContext, GameHandler, GameRegistry, SessionSenders, handle_connection,
};
use crate::{ClientRequest, Dispatch, GameSettings, RoomService, SessionId, SharedGameState};
use futures_util::{FutureExt, SinkExt, StreamExt};
use share_type_public::{GameId, WsResponseCode};
use std::{
    collections::HashMap,
    io,
    panic::AssertUnwindSafe,
    pin::Pin,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct RecursivePayload(Arc<AtomicUsize>);

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(Self(self.0.clone()));
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Read,
    Write,
}

struct FaultyStream {
    stream: TcpStream,
    failure: Failure,
    armed: Arc<AtomicBool>,
    drops: Arc<AtomicUsize>,
}

impl FaultyStream {
    fn fail(&self, reading: bool) {
        if reading == matches!(self.failure, Failure::Read)
            && self.armed.swap(false, Ordering::SeqCst)
        {
            std::panic::panic_any(RecursivePayload(self.drops.clone()));
        }
    }
}

impl AsyncRead for FaultyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.fail(true);
        Pin::new(&mut this.stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for FaultyStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.fail(false);
        Pin::new(&mut this.stream).poll_write(cx, buffer)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

struct Handler;
impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        GameId::LANDLORD
    }
    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(SharedGameState::new())
    }
    fn build_room_settings(&self) -> crate::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }
    fn handle_game_request(
        &mut self,
        room: &mut RoomService,
        session: SessionId,
        request: ClientRequest,
    ) -> Dispatch {
        room.error_response(session, request.route, WsResponseCode::OK)
    }
}

async fn receive(
    client: &mut Client,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = client.next().await {
            let frame = frame.expect("healthy peer retains its connection");
            if let Message::Text(text) = frame {
                let value = serde_json::from_str(&text).unwrap();
                if predicate(&value) {
                    return value;
                }
            }
        }
        panic!("expected response before connection closes")
    })
    .await
    .unwrap()
}

async fn join(client: &mut Client, name: &str) {
    let route = share_type_public::Routes::JOIN as i32;
    client.send(Message::Text(serde_json::json!({
        "route": route, "data": {"name": name, "password": "transport-failure", "game_id": GameId::LANDLORD as i32},
    }).to_string().into())).await.unwrap();
    let response = receive(client, |value| value["route"] == route).await;
    assert_eq!(response["code"], WsResponseCode::JOINED as i32);
}

#[tokio::test]
async fn recursive_transport_payload_cannot_skip_disconnect_or_leak_runtime_resources() {
    const CHILD_ENV: &str = "WS_COMMON_TRANSPORT_CLEANUP_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        let output = tokio::task::spawn_blocking(|| Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "runtime::transport::tests::cleanup::recursive_transport_payload_cannot_skip_disconnect_or_leak_runtime_resources", "--nocapture"])
            .env(CHILD_ENV, "1").output().unwrap()).await.unwrap();
        assert!(
            output.status.success(),
            "transport cleanup child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for failure in [Failure::Read, Failure::Write] {
        assert_cleanup(failure).await;
    }
}

async fn assert_cleanup(failure: Failure) {
    let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let address = listener.local_addr().unwrap();
    let mut registry = GameRegistry::new();
    registry.register(Handler).unwrap();
    let service = registry.first_slot().unwrap().room_service.clone();
    let registry = Arc::new(registry);
    let inbound = registry.inbound_budget.available_permits();
    let outbound = registry.outbound_budget.available_permits();
    let senders: SessionSenders = Arc::new(Mutex::new(HashMap::new()));
    let slots = Arc::new(Semaphore::new(2));
    let handshakes = Arc::new(Semaphore::new(2));
    let (stop, signal) = runtime_stop_channel();
    let armed = Arc::new(AtomicBool::new(false));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut clients = Vec::new();
    let mut tasks = Vec::new();
    for session_id in 1..=2 {
        let listener = listener.clone();
        let context = ConnectionContext {
            idle_timeout: Duration::from_secs(60),
            heartbeat_interval: Duration::from_secs(20),
            senders: senders.clone(),
            registry: registry.clone(),
            stop_signal: signal.clone(),
            connection_permit: slots.clone().acquire_owned().await.unwrap(),
            handshake_permit: handshakes.clone().acquire_owned().await.unwrap(),
        };
        let armed = if session_id == 1 {
            armed.clone()
        } else {
            Arc::new(AtomicBool::new(false))
        };
        let drops = drops.clone();
        tasks.push(tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            handle_connection(
                FaultyStream {
                    stream,
                    failure,
                    armed,
                    drops,
                },
                peer,
                session_id,
                context,
            )
            .await
        }));
        let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
        join(&mut client, if session_id == 1 { "owner" } else { "guest" }).await;
        clients.push(client);
    }
    assert_eq!(
        service
            .lock()
            .await
            .connected_session_ids("transport-failure")
            .len(),
        2
    );
    assert_eq!(handshakes.available_permits(), 2);
    armed.store(true, Ordering::SeqCst);
    match failure {
        Failure::Read => clients[0].send(Message::Text("{}".into())).await.unwrap(),
        Failure::Write => senders
            .lock()
            .await
            .get(&1)
            .unwrap()
            .send(Message::Text("trigger".into()))
            .unwrap(),
    }
    let actor = tasks.remove(0);
    match tokio::time::timeout(Duration::from_secs(2), actor)
        .await
        .unwrap()
    {
        Ok(result) => result.unwrap(),
        Err(error) => {
            if error.is_panic() {
                crate::callback::discard_callback_panic(error.into_panic());
            }
            panic!("transport payload must not escape the connection cleanup");
        }
    }
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(slots.available_permits(), 1);
    assert!(!senders.lock().await.contains_key(&1));
    assert_eq!(
        service
            .lock()
            .await
            .connected_session_ids("transport-failure"),
        vec![2]
    );
    assert_eq!(service.lock().await.room_key_of(1), None);
    let inactive = receive(&mut clients[1], |value| value["data"]["away"] == true).await;
    assert_eq!(inactive["data"]["name"], "owner");
    clients[1]
        .send(Message::Text(
            serde_json::json!({"route": 5902, "data": {}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(
        receive(&mut clients[1], |value| value["route"] == 5902).await["code"],
        WsResponseCode::OK as i32
    );
    stop.stop();
    for task in tasks {
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    super::super::super::lifecycle::close_games(&registry)
        .await
        .unwrap();
    assert_eq!(slots.available_permits(), 2);
    assert!(senders.lock().await.is_empty());
    {
        let room = service.lock().await;
        assert!(room.connected_session_ids("transport-failure").is_empty());
        assert_eq!(room.room_key_of(2), None);
        // 运行时统计允许保留已停止的房间快照；检查其任务和在线成员已结束。
        let common = room.room_common_state("transport-failure").unwrap();
        let common = common.lock().unwrap();
        assert!(common.stop_requested);
        assert!(common.is_disconnected(0));
        assert!(common.is_disconnected(1));
    }
    assert_eq!(registry.inbound_budget.available_permits(), inbound);
    assert_eq!(registry.outbound_budget.available_permits(), outbound);
    drop(clients);
    drop(listener);
    assert!(TcpListener::bind(address).await.is_ok());
}

#[tokio::test]
async fn shutdown_reaps_all_recursive_payloads_and_suppresses_normal_cancellation_logs() {
    use std::io::Write;
    #[derive(Clone)]
    struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let logs = Logs(Arc::new(std::sync::Mutex::new(Vec::new())));
    let output = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || output.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let drops = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..3 {
        let drops = drops.clone();
        handles.push(tokio::spawn(async move {
            std::panic::panic_any(RecursivePayload(drops));
        }));
    }
    while handles.iter().any(|task| !task.is_finished()) {
        tokio::task::yield_now().await;
    }
    let mut tasks = ConnectionTasks {
        heartbeat: handles.pop().unwrap(),
        writer: handles.pop().unwrap(),
        reader: handles.pop().unwrap(),
    };
    if let Err(payload) = AssertUnwindSafe(tasks.shutdown()).catch_unwind().await {
        crate::callback::discard_callback_panic(payload);
        panic!("all transport payloads must be isolated");
    }
    assert_eq!(drops.load(Ordering::SeqCst), 3);
    let failures = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        failures
            .matches("websocket transport task panicked")
            .count(),
        3
    );
    for category in ["reader", "writer", "heartbeat"] {
        assert!(failures.contains(category));
    }
    let mut tasks = ConnectionTasks {
        reader: tokio::spawn(pending()),
        writer: tokio::spawn(pending()),
        heartbeat: tokio::spawn(pending()),
    };
    tasks.shutdown().await;
    assert_eq!(
        String::from_utf8(logs.0.lock().unwrap().clone()).unwrap(),
        failures
    );
}
