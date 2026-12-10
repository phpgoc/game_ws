use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

mod listener;

struct RecursivePayload {
    drops: Arc<AtomicUsize>,
    nested: bool,
}

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        self.drops
            .fetch_add(if self.nested { 100 } else { 1 }, Ordering::SeqCst);
        std::panic::panic_any(Self {
            drops: self.drops.clone(),
            nested: true,
        });
    }
}

#[derive(Debug)]
struct DropError(Arc<AtomicUsize>);

impl std::fmt::Display for DropError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private-connection-error")
    }
}

impl std::error::Error for DropError {}

impl Drop for DropError {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(RecursivePayload {
            drops: self.0.clone(),
            nested: true,
        });
    }
}

fn assert_contained(result: std::thread::Result<()>) {
    if let Err(payload) = result {
        std::mem::forget(payload);
        panic!("connection supervision must contain payload destruction");
    }
}

#[tokio::test]
async fn supervision_contains_recursive_panic_and_error_destruction() {
    for panics in [false, true] {
        let drops = Arc::new(AtomicUsize::new(0));
        let observed = drops.clone();
        let connection = async move {
            if panics {
                std::panic::panic_any(RecursivePayload {
                    drops: observed,
                    nested: false,
                });
            }
            Err(anyhow::Error::new(DropError(observed)))
        };
        let result = AssertUnwindSafe(supervise(connection, 1, "127.0.0.1:12345".parse().unwrap()))
            .catch_unwind()
            .await;
        assert_contained(result);
        assert_eq!(drops.load(Ordering::SeqCst), if panics { 1 } else { 101 });
    }
    supervise(async { Ok(()) }, 2, "127.0.0.1:12346".parse().unwrap()).await;
}

#[tokio::test]
async fn reaping_contains_recursive_payloads_and_accepts_success_and_cancellation() {
    let drops = Arc::new(AtomicUsize::new(0));
    let observed = drops.clone();
    let task = tokio::spawn(async move {
        std::panic::panic_any(RecursivePayload {
            drops: observed,
            nested: false,
        });
    });
    let result = task.await;
    assert!(result.as_ref().unwrap_err().is_panic());
    assert_contained(catch_unwind(AssertUnwindSafe(|| {
        finish(result, "connection")
    })));
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let task = tokio::spawn(std::future::pending::<()>());
    task.abort();
    let result = task.await;
    assert!(result.as_ref().unwrap_err().is_cancelled());
    finish(result, "connection");
    finish(Ok(()), "connection");
}

#[tokio::test]
async fn shutdown_reaps_all_transports_without_leaking_budget_or_skipping_the_tail() {
    let drops = Arc::new(AtomicUsize::new(0));
    let budget = Arc::new(tokio::sync::Semaphore::new(3));
    let mut handles = Vec::new();
    for _ in 0..3 {
        let permit = budget.clone().acquire_owned().await.unwrap();
        let drops = drops.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            std::panic::panic_any(RecursivePayload {
                drops,
                nested: false,
            });
        }));
    }
    assert_eq!(budget.available_permits(), 0);
    while handles.iter().any(|task| !task.is_finished()) {
        tokio::task::yield_now().await;
    }
    let mut tasks = ConnectionTasks {
        heartbeat: handles.pop().unwrap(),
        writer: handles.pop().unwrap(),
        reader: handles.pop().unwrap(),
    };
    assert_contained(AssertUnwindSafe(tasks.shutdown()).catch_unwind().await);
    assert_eq!(drops.load(Ordering::SeqCst), 3);
    assert_eq!(budget.available_permits(), 3);
}

#[tokio::test]
async fn dropping_the_owner_still_cancels_every_pending_transport() {
    let mut handles = Vec::new();
    let mut released = Vec::new();
    for _ in 0..3 {
        let (owner, receiver) = tokio::sync::oneshot::channel::<()>();
        released.push(receiver);
        handles.push(tokio::spawn(async move {
            let _owner = owner;
            std::future::pending().await
        }));
    }
    drop(ConnectionTasks {
        heartbeat: handles.pop().unwrap(),
        writer: handles.pop().unwrap(),
        reader: handles.pop().unwrap(),
    });
    for receiver in released {
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), receiver)
                .await
                .expect("every owned transport must be cancelled")
                .is_err()
        );
    }
}

#[test]
fn task_failure_diagnostics_never_format_panic_text_in_either_build() {
    const CHILD_ENV: &str = "P2P_TASK_FAILURE_LOG_PROBE";
    const PRIVATE: &str = "private-panic-content";
    if std::env::var_os(CHILD_ENV).is_some() {
        // 这里只验证应用诊断，不把 Rust 的全局 panic hook 输出混入日志。
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .finish();
        let _guard = tracing_subscriber::util::SubscriberInitExt::set_default(subscriber);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let task = tokio::spawn(async { panic!("{PRIVATE}\nforged-log-line") });
                finish(task.await, "connection");
                supervise(
                    async { panic!("{PRIVATE}\nforged-log-line") },
                    3,
                    "127.0.0.1:12347".parse().unwrap(),
                )
                .await;
            });
        std::panic::set_hook(hook);
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "runtime::connection_tasks::tests::task_failure_diagnostics_never_format_panic_text_in_either_build", "--nocapture"])
        .env(CHILD_ENV, "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "task diagnostic child must finish");
    let logs = String::from_utf8(output.stderr).unwrap();
    assert_eq!(logs.matches("p2p connection task failed").count(), 2);
    assert!(logs.contains("panic"));
    assert!(!logs.contains(PRIVATE));
    assert!(!logs.contains("forged-log-line"));
    assert!(logs.len() < 1024);
}
