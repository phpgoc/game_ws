use super::*;
use std::{
    io::Write,
    process::Command,
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
};

const PRIVATE_ROOM: &str = "private-background-room-key";
const PRIVATE_PANIC: &str = "private-background-panic-content";

#[derive(Clone)]
struct LogBuffer(Arc<StdMutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn private_room() -> RoomService {
    let mut room = room();
    room.handle_common_request(
        4,
        &ClientRequest {
            route: Routes::JOIN as i32,
            data: serde_json::json!({
                "name": "private-owner", "password": PRIVATE_ROOM,
                "game_id": GameId::LANDLORD as i32,
            }),
        },
        GameId::LANDLORD,
        || (GameSettings::new(1, 3), HashMap::new()),
    )
    .unwrap();
    assert_eq!(room.room_key_of(4).as_deref(), Some(PRIVATE_ROOM));
    room
}

#[tokio::test]
async fn background_diagnostics_omit_private_room_keys_and_panic_contents() {
    const PROBE_ENV: &str = "WS_TEST_BACKGROUND_DIAGNOSTICS_PROBE";
    if std::env::var(PROBE_ENV).as_deref() != Ok("emit") {
        // tracing 的 callsite 缓存由进程共享，独立进程避免其他并行测试的
        // subscriber 影响本回归是否收到后台任务事件。
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "room::background::tests::diagnostics::background_diagnostics_omit_private_room_keys_and_panic_contents",
                "--nocapture",
            ])
            .env(PROBE_ENV, "emit")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "background diagnostics probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .rev()
                .take(2048)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        );
        return;
    }
    let logs = Arc::new(StdMutex::new(Vec::new()));
    let output = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || LogBuffer(output.clone()))
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    for replaced in [false, true] {
        let service = Arc::new(Mutex::new(private_room()));
        let senders = Arc::new(Mutex::new(HashMap::new()));
        let (sender, mut messages, _) = session_sender_channel(8);
        senders.lock().await.insert(4, sender);
        let (release, pending) = tokio::sync::oneshot::channel();
        let (started, starting) = tokio::sync::oneshot::channel();
        let healthy = service.lock().await.room_common_state("healthy").unwrap();
        let stale_guard = service.lock().await.game_loop_guard(PRIVATE_ROOM).unwrap();
        {
            let room = service.lock().await;
            assert!(room.game_loop_guard(PRIVATE_ROOM).unwrap().spawn(
                service.clone(),
                senders.clone(),
                async move {
                    started.send(()).unwrap();
                    pending.await.unwrap();
                    std::panic::panic_any(
                        format!("{PRIVATE_PANIC}\nforged-background-line\n").repeat(4096),
                    );
                },
            ));
        }
        tokio::time::timeout(Duration::from_secs(2), starting)
            .await
            .unwrap()
            .unwrap();
        let current = {
            let mut room = service.lock().await;
            if replaced {
                room.reset_room_common_state_for_new_game(PRIVATE_ROOM)
                    .unwrap();
            }
            room.room_common_state(PRIVATE_ROOM).unwrap()
        };
        release.send(()).unwrap();
        let (tasks, failures) = {
            let mut room = service.lock().await;
            assert!(!healthy.lock().unwrap().stop_requested);
            room.close_runtime_tasks()
        };
        assert_eq!(failures, 0);
        assert_eq!(crate::official::drain_official_tasks(tasks).await, 1);
        assert!(!stale_guard.spawn(service.clone(), senders, async {}));
        let room = service.lock().await;
        assert_eq!(room.room_exists(PRIVATE_ROOM), replaced);
        assert!(healthy.lock().unwrap().stop_requested);
        if replaced {
            assert!(Arc::ptr_eq(
                &room.room_common_state(PRIVATE_ROOM).unwrap(),
                &current
            ));
            assert!(
                messages.try_recv().is_err(),
                "old loop cannot retire replacement"
            );
            assert_eq!(room.room_key_of(4).as_deref(), Some(PRIVATE_ROOM));
        } else {
            let frame = messages.try_recv().expect("retired peer receives DISBAND");
            let tokio_tungstenite::tungstenite::Message::Text(text) = frame else {
                panic!("text event")
            };
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["code"], WsCode::DISBAND as i32);
            assert_eq!(room.room_key_of(4), None);
        }
    }
    let output = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        !output.contains(PRIVATE_ROOM),
        "private room key in diagnostics: {output}"
    );
    assert!(
        !output.contains(PRIVATE_PANIC),
        "panic contents in diagnostics"
    );
    assert!(!output.contains("forged-background-line"));
    assert!(
        output.len() < 4096,
        "background diagnostics must have bounded fields"
    );
    assert!(output.contains("game loop panicked"));
}

struct PanickingPayload {
    service: Arc<Mutex<RoomService>>,
    cleaned_before_drop: Arc<AtomicBool>,
}

impl Drop for PanickingPayload {
    fn drop(&mut self) {
        let cleaned = self
            .service
            .try_lock()
            .is_ok_and(|room| !room.room_exists(PRIVATE_ROOM) && room.room_key_of(4).is_none());
        self.cleaned_before_drop.store(cleaned, Ordering::SeqCst);
        panic!("injected panic payload destructor failure");
    }
}

#[tokio::test]
async fn panic_payload_destructor_runs_after_retirement_and_outside_the_room_lock() {
    let service = Arc::new(Mutex::new(private_room()));
    let senders = Arc::new(Mutex::new(HashMap::new()));
    let (sender, mut messages, _) = session_sender_channel(8);
    senders.lock().await.insert(4, sender);
    let cleaned = Arc::new(AtomicBool::new(false));
    let payload = PanickingPayload {
        service: service.clone(),
        cleaned_before_drop: cleaned.clone(),
    };
    {
        let room = service.lock().await;
        assert!(room.game_loop_guard(PRIVATE_ROOM).unwrap().spawn(
            service.clone(),
            senders,
            async move {
                std::panic::panic_any(payload);
            },
        ));
    }
    let (tasks, failures) = service.lock().await.close_runtime_tasks();
    assert_eq!(failures, 0);
    assert_eq!(crate::official::drain_official_tasks(tasks).await, 1);
    assert!(!service.lock().await.room_exists(PRIVATE_ROOM));
    let tokio_tungstenite::tungstenite::Message::Text(text) = messages
        .try_recv()
        .expect("DISBAND is queued before payload destructor")
    else {
        panic!("text event");
    };
    let event: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["code"], WsCode::DISBAND as i32);
    assert!(
        cleaned.load(Ordering::SeqCst),
        "payload is released after room lock and member cleanup"
    );
}
