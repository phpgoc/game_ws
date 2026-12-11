use super::*;
use futures_util::FutureExt;
use std::{
    io::Write,
    panic::AssertUnwindSafe,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

struct RecursivePayload {
    dropped: Arc<AtomicUsize>,
    nested: bool,
    disposed: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        self.dropped
            .fetch_add(if self.nested { 100 } else { 1 }, Ordering::SeqCst);
        if let Some(disposed) = self.disposed.take() {
            let _ = disposed.send(());
        }
        std::panic::panic_any(Self {
            dropped: self.dropped.clone(),
            nested: true,
            disposed: None,
        });
    }
}

fn contained<T>(result: std::thread::Result<T>) -> T {
    match result {
        Ok(value) => value,
        Err(payload) => {
            // 旧实现会带出二次载荷；测试只记录失败，避免再次析构导致进程终止。
            std::mem::forget(payload);
            panic!("calculation failure must return fallback without unwinding the game loop");
        }
    }
}

#[tokio::test]
async fn recursive_worker_panic_returns_fallback_releases_capacity_and_allows_next_action() {
    let slots = Arc::new(Semaphore::new(1));
    let dropped = Arc::new(AtomicUsize::new(0));
    let payload = dropped.clone();
    let outcome = contained(
        AssertUnwindSafe(calculate_automatic_action::<u8, _>(
            slots.clone(),
            || async { true },
            move || {
                std::panic::panic_any(RecursivePayload {
                    dropped: payload,
                    nested: false,
                    disposed: None,
                });
            },
        ))
        .catch_unwind()
        .await,
    );
    assert!(matches!(outcome, AutomaticCalculation::Current(None)));
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert_eq!(slots.available_permits(), 1);
    assert!(matches!(
        calculate_automatic_action(slots.clone(), || async { true }, || Some(7)).await,
        AutomaticCalculation::Current(Some(7))
    ));
    assert_eq!(slots.available_permits(), 1);
}

#[derive(Clone, Copy)]
enum CallerExit {
    Timeout,
    Stale,
    Cancelled,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_calculations_contain_late_panics_and_release_capacity() {
    const PROBE: &str = "WS_TEST_AUTOMATIC_LATE_PANIC_PROBE";
    if std::env::var(PROBE).as_deref() != Ok("run") {
        // 旧实现可能在工作线程析构无人接收的递归载荷时终止进程。
        // 使用独立子进程验证真实丢弃路径，避免掩盖这个回归或中断其他测试。
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "automatic::tests::abandoned_calculations_contain_late_panics_and_release_capacity",
                "--nocapture",
            ])
            .env(PROBE, "run")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for ending in [
        CallerExit::Timeout,
        CallerExit::Stale,
        CallerExit::Cancelled,
    ] {
        let slots = Arc::new(Semaphore::new(1));
        let dropped = Arc::new(AtomicUsize::new(0));
        let current = Arc::new(AtomicBool::new(true));
        let check = current.clone();
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (disposed, disposal) = tokio::sync::oneshot::channel();
        let payload = dropped.clone();
        let task = tokio::spawn(calculate_automatic_action::<u8, _>(
            slots.clone(),
            move || std::future::ready(check.load(Ordering::SeqCst)),
            move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
                std::panic::panic_any(RecursivePayload {
                    dropped: payload,
                    nested: false,
                    disposed: Some(disposed),
                });
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        match ending {
            CallerExit::Stale => current.store(false, Ordering::SeqCst),
            CallerExit::Cancelled => task.abort(),
            CallerExit::Timeout => {}
        }
        let outcome = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap();
        match ending {
            CallerExit::Stale => assert!(matches!(outcome.unwrap(), AutomaticCalculation::Stale)),
            CallerExit::Timeout => assert!(matches!(
                outcome.unwrap(),
                AutomaticCalculation::Current(None)
            )),
            CallerExit::Cancelled => assert!(matches!(outcome, Err(error) if error.is_cancelled())),
        }
        assert_eq!(
            slots.available_permits(),
            0,
            "running worker retains its slot"
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let next = calculate_automatic_action(
            slots.clone(),
            || async { true },
            move || {
                observed.fetch_add(1, Ordering::SeqCst);
                Some(9)
            },
        );
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), disposal)
            .await
            .unwrap()
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(2), &mut next)
            .await
            .unwrap();
        assert!(matches!(outcome, AutomaticCalculation::Current(Some(9))));
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[derive(Clone)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn calculation_failure_diagnostics_omit_panic_contents() {
    const PROBE: &str = "WS_TEST_AUTOMATIC_DIAGNOSTICS_PROBE";
    if std::env::var(PROBE).as_deref() != Ok("emit") {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "automatic::tests::calculation_failure_diagnostics_omit_panic_contents",
                "--nocapture",
            ])
            .env(PROBE, "emit")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let logs = Arc::new(Mutex::new(Vec::new()));
    let output = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || LogBuffer(output.clone()))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let outcome = calculate_automatic_action::<u8, _>(
        Arc::new(Semaphore::new(1)),
        || async { true },
        || panic!("private-automatic-hand-and-room-panic"),
    )
    .await;
    assert!(matches!(outcome, AutomaticCalculation::Current(None)));
    let output = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        output.contains("automatic action calculation failed"),
        "{output}"
    );
    assert!(output.contains("failure_kind=\"panic\""), "{output}");
    assert!(
        !output.contains("private-automatic-hand-and-room-panic"),
        "{output}"
    );
}
