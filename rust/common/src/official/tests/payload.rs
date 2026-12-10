use super::*;
use futures_util::FutureExt;
use std::{
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct RecursivePayload {
    dropped: Arc<AtomicUsize>,
    nested: bool,
    probe: Option<Probe>,
}

impl Drop for RecursivePayload {
    fn drop(&mut self) {
        if let Some(probe) = &self.probe {
            probe.observe();
        }
        self.dropped
            .fetch_add(if self.nested { 100 } else { 1 }, Ordering::SeqCst);
        std::panic::panic_any(Self {
            dropped: self.dropped.clone(),
            nested: true,
            probe: None,
        });
    }
}

struct Probe {
    tasks: Weak<std::sync::Mutex<OfficialTaskState>>,
    unlocked: Arc<AtomicBool>,
    close_on_drop: bool,
}

impl Probe {
    fn observe(&self) {
        let tasks = self.tasks.upgrade().unwrap();
        let unlocked = tasks.try_lock().is_ok();
        self.unlocked.store(unlocked, Ordering::SeqCst);
        if self.close_on_drop && unlocked {
            drop(OfficialTasks(tasks).close());
        }
    }
}

struct DropError {
    dropped: Arc<AtomicUsize>,
    probe: Option<Probe>,
    panic_on_drop: bool,
}

impl fmt::Debug for DropError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("private-error-body")
    }
}
impl fmt::Display for DropError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("private-error-body")
    }
}
impl std::error::Error for DropError {}

impl Drop for DropError {
    fn drop(&mut self) {
        if let Some(probe) = &self.probe {
            probe.observe();
        }
        self.dropped.fetch_add(1, Ordering::SeqCst);
        if self.panic_on_drop {
            std::panic::panic_any(RecursivePayload {
                dropped: self.dropped.clone(),
                nested: true,
                probe: None,
            });
        }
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
async fn task_drain_contains_error_and_panic_payload_destruction_until_healthy_work_finishes() {
    for task_panics in [false, true] {
        let tasks = OfficialTasks::default();
        let handle = ready(&tasks);
        let dropped = Arc::new(AtomicUsize::new(0));
        let (release, released) = oneshot::channel();
        let (complete, completed) = oneshot::channel();
        assert!(handle.spawn_settlement(move |_| async move {
            released.await.unwrap();
            complete.send(()).unwrap();
        }));
        let observed = dropped.clone();
        let (failed, failure) = oneshot::channel();
        assert!(handle.spawn_settlement(move |_| async move {
            failed.send(()).unwrap();
            if task_panics {
                std::panic::panic_any(RecursivePayload {
                    dropped: observed,
                    nested: false,
                    probe: None,
                });
            }
            Err::<(), _>(DropError {
                dropped: observed,
                probe: None,
                panic_on_drop: true,
            })
        }));
        failure.await.unwrap();
        let drain = tokio::spawn(async move {
            contained(
                AssertUnwindSafe(drain_official_tasks(tasks.close()))
                    .catch_unwind()
                    .await,
            )
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while dropped.load(Ordering::SeqCst) == 0 && !drain.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            if task_panics { 1 } else { 101 },
            "error and first panic payload are released, recursive secondary is retained"
        );
        assert!(
            !drain.is_finished(),
            "shutdown still waits for accepted healthy work"
        );
        release.send(()).ok();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), drain)
                .await
                .unwrap()
                .unwrap(),
            Some(1),
            "one failed task must not cancel or skip the other accepted task",
        );
        completed
            .await
            .expect("accepted healthy work must complete");
    }
}

#[tokio::test]
async fn reaping_failed_tasks_releases_the_registry_lock_before_destroying_errors() {
    for (task_panics, panic_on_drop) in [(false, false), (false, true), (true, true)] {
        let tasks = OfficialTasks::default();
        let handle = ready(&tasks);
        let dropped = Arc::new(AtomicUsize::new(0));
        let unlocked = Arc::new(AtomicBool::new(false));
        let probe = Probe {
            tasks: Arc::downgrade(&tasks.0),
            unlocked: unlocked.clone(),
            close_on_drop: false,
        };
        let observed = dropped.clone();
        let (failed, failure) = oneshot::channel();
        assert!(handle.spawn_settlement(move |_| async move {
            failed.send(()).unwrap();
            if task_panics {
                std::panic::panic_any(RecursivePayload {
                    dropped: observed,
                    nested: false,
                    probe: Some(probe),
                });
            }
            Err::<(), _>(DropError {
                dropped: observed,
                probe: Some(probe),
                panic_on_drop,
            })
        }));
        failure.await.unwrap();
        let (sent, received) = oneshot::channel();
        let accepted = contained(catch_unwind(AssertUnwindSafe(|| {
            handle.spawn_settlement(move |_| async move {
                sent.send(()).unwrap();
            })
        })));
        assert_eq!(
            accepted,
            Some(true),
            "a failed task destructor cannot break the next registration"
        );
        assert!(
            unlocked.load(Ordering::SeqCst),
            "destructors run outside the registry lock"
        );
        assert!(!tasks.0.is_poisoned());
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            if panic_on_drop && !task_panics {
                101
            } else {
                1
            }
        );
        assert_eq!(tasks.0.lock().unwrap().failed_tasks, 1);
        assert_eq!(drain_official_tasks(tasks.close()).await, 1);
        received.await.unwrap();
        assert_eq!(drain_official_tasks(tasks.close()).await, 0);
    }
}

#[tokio::test]
async fn shutdown_started_during_failure_destruction_rechecks_pending_task_admission() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    let unlocked = Arc::new(AtomicBool::new(false));
    let error = DropError {
        dropped: Arc::default(),
        probe: Some(Probe {
            tasks: Arc::downgrade(&tasks.0),
            unlocked: unlocked.clone(),
            close_on_drop: true,
        }),
        panic_on_drop: false,
    };
    let (failed, failure) = oneshot::channel();
    assert!(handle.spawn_settlement(move |_| async move {
        failed.send(()).unwrap();
        Err::<(), _>(error)
    }));
    failure.await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let accepted = handle.spawn_settlement(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        async {}
    });
    assert!(
        !accepted,
        "a close during lock-free disposal must reject the pending task"
    );
    assert!(unlocked.load(Ordering::SeqCst));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        drain_official_tasks(tasks.close()).await,
        1,
        "the rejected registration is reported"
    );
}
