use super::*;
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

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

#[derive(Debug)]
struct DropError(Arc<AtomicUsize>);

impl fmt::Display for DropError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("private-connection-error")
    }
}
impl std::error::Error for DropError {}

impl Drop for DropError {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(RecursivePayload {
            dropped: self.0.clone(),
            nested: true,
        });
    }
}

fn contained<T>(result: std::thread::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(payload) => {
            std::mem::forget(payload);
            None
        }
    }
}

#[tokio::test]
async fn supervision_contains_recursive_panic_and_error_destruction() {
    for panics in [false, true] {
        let dropped = Arc::new(AtomicUsize::new(0));
        let observed = dropped.clone();
        let connection = async move {
            if panics {
                std::panic::panic_any(RecursivePayload {
                    dropped: observed,
                    nested: false,
                });
            }
            Err(anyhow::Error::new(DropError(observed)))
        };
        let result = AssertUnwindSafe(supervise_connection(
            connection,
            1,
            "127.0.0.1:10000".parse().unwrap(),
        ))
        .catch_unwind()
        .await;
        assert_eq!(contained(result), Some(()));
        assert_eq!(dropped.load(Ordering::SeqCst), if panics { 1 } else { 101 });
    }
    supervise_connection(async { Ok(()) }, 2, "127.0.0.1:10001".parse().unwrap()).await;
}

#[tokio::test]
async fn connection_reaping_contains_recursive_payloads_and_handles_success_and_cancellation() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let observed = dropped.clone();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        std::panic::panic_any(RecursivePayload {
            dropped: observed,
            nested: false,
        });
    });
    tasks.spawn(async {});
    while let Some(result) = tasks.join_next().await {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| finish_connection_task(result)));
        assert_eq!(contained(result), Some(()));
    }
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    let task = tokio::spawn(std::future::pending::<()>());
    task.abort();
    let result = task.await;
    assert!(result.as_ref().unwrap_err().is_cancelled());
    finish_connection_task(result);
}
