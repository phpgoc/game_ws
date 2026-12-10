use super::*;
use std::{process::Command, time::Duration};
use tokio::sync::oneshot;
use tracing_subscriber::util::SubscriberInitExt;

mod payload;

#[tokio::test]
async fn task_failure_logs_classify_errors_without_logging_their_contents() {
    const CHILD_ENV: &str = "WS_COMMON_OFFICIAL_TASK_LOG_CHILD";
    const PRIVATE_MARKER: &str = "private-task-error-marker";
    if std::env::var_os(CHILD_ENV).is_some() {
        let _guard = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::ERROR)
            .with_writer(std::io::stderr)
            .finish()
            .set_default();
        let tasks = OfficialTasks::default();
        let private_error = format!("{PRIVATE_MARKER}\n{}", "x".repeat(16 * 1024));
        assert!(ready(&tasks).spawn_settlement(move |_| async move {
            Err::<(), _>(anyhow::anyhow!(private_error))
        }));
        assert_eq!(drain_official_tasks(tasks.close()).await, 1);
        return;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "official::tests::task_failure_logs_classify_errors_without_logging_their_contents",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .output()
        .unwrap();
    let logs = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "task log subprocess failed: {logs}"
    );
    assert!(
        logs.contains("failure_kind=\"task_error\""),
        "failure category is retained: {logs}"
    );
    assert!(
        !logs.contains(PRIVATE_MARKER),
        "error contents must not enter service logs"
    );
    assert!(
        logs.len() < 1024,
        "log size must not scale with task error contents"
    );
}

#[tokio::test]
async fn rejected_settlement_does_not_call_its_future_constructor() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    let drain = tasks.close();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let constructor_calls = calls.clone();
    assert!(!handle.spawn_settlement(move |_| {
        constructor_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::ready(())
    }));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(drain_official_tasks(drain).await, 1);
}

#[tokio::test]
async fn settlement_without_a_tokio_runtime_is_reported_during_shutdown() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let constructor_calls = Arc::clone(&calls);
    assert!(
        !std::thread::spawn(move || {
            handle.spawn_settlement(move |_| {
                constructor_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(())
            })
        })
        .join()
        .unwrap()
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(drain_official_tasks(tasks.close()).await, 1);
}

#[tokio::test]
async fn future_constructor_panic_is_isolated_from_the_caller_and_other_settlements() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    let accepted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle.spawn_settlement(|_| -> std::future::Ready<()> {
            panic!("injected settlement constructor panic")
        })
    }));
    assert!(
        accepted.is_ok(),
        "constructing a settlement must run inside its task"
    );
    assert!(accepted.unwrap());
    let (sent, result) = oneshot::channel();
    assert!(handle.spawn_settlement(move |_| async move {
        sent.send(()).unwrap();
    }));
    drain_official_tasks(tasks.close()).await;
    result.await.unwrap();
}

#[tokio::test]
async fn accepted_settlement_constructs_its_future_on_the_worker() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let constructor_calls = calls.clone();
    let (sent, result) = oneshot::channel();
    assert!(handle.spawn_settlement(move |handle| {
        constructor_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async move {
            assert_eq!(handle.wait().await.unwrap().id, 101);
            sent.send(()).unwrap();
        }
    }));
    // current-thread runtime 未让出执行权，已接受的任务尚未被轮询。
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    drain_official_tasks(tasks.close()).await;
    result.await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

fn ready(tasks: &OfficialTasks) -> OfficialMatchHandle {
    OfficialMatchHandle::ready(
        OfficialMatchInfo {
            id: 101,
            user_ids_by_position: HashMap::new(),
        },
        tasks.clone(),
    )
}

#[tokio::test]
async fn creation_error_wakes_waiters_and_does_not_skip_other_accepted_work() {
    let tasks = OfficialTasks::default();
    let (release, pending) = oneshot::channel();
    let (finalized, finalizer) = oneshot::channel::<i32>();
    let handle = OfficialMatchHandle::spawn(
        &tokio::runtime::Handle::current(),
        tasks.clone(),
        async move {
            pending.await.unwrap();
            Err(anyhow::anyhow!("injected match creation write failure"))
        },
        move |id| async move {
            finalized.send(id).unwrap();
        },
    )
    .unwrap();
    let (settled, settlement) = oneshot::channel();
    assert!(handle.spawn_settlement(move |handle| async move {
        assert!(handle.wait().await.is_none());
        settled.send(()).unwrap();
    }));
    let (saved, healthy) = oneshot::channel();
    assert!(ready(&tasks).spawn_settlement(move |_| async move {
        saved.send(()).unwrap();
    }));
    let drain = tokio::spawn(drain_official_tasks(tasks.close()));
    healthy.await.unwrap();
    assert!(!drain.is_finished(), "stop must wait for accepted creation");
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), drain)
            .await
            .unwrap()
            .unwrap(),
        1
    );
    settlement.await.unwrap();
    assert!(
        finalizer.await.is_err(),
        "failed creation must not finalize"
    );
    assert!(handle.get().is_none());
    assert!(handle.wait().await.is_none());
}

#[tokio::test]
async fn closed_task_scope_rejects_new_settlements_and_keeps_other_scopes_open() {
    let first = OfficialTasks::default();
    let second = OfficialTasks::default();
    let handle = ready(&first);
    drain_official_tasks(first.close()).await;
    let (sent, result) = oneshot::channel();
    assert!(!handle.spawn_settlement(|_| async move {
        sent.send(()).unwrap();
    }));
    assert!(result.await.is_err());
    let (sent, result) = oneshot::channel();
    assert!(ready(&second).spawn_settlement(|_| async move {
        sent.send(()).unwrap();
    }));
    drain_official_tasks(second.close()).await;
    result.await.unwrap();
}

#[tokio::test]
async fn settlement_panic_does_not_skip_other_accepted_tasks() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    assert!(handle.spawn_settlement::<_, ()>(|_| async { panic!("injected settlement panic") }));
    let (sent, result) = oneshot::channel();
    assert!(handle.spawn_settlement(|_| async move {
        sent.send(()).unwrap();
    }));
    drain_official_tasks(tasks.close()).await;
    result.await.unwrap();
}

#[tokio::test]
async fn settlement_error_is_reported_after_other_accepted_tasks_finish() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    assert!(handle.spawn_settlement(|_| async {
        Err::<(), _>(std::io::Error::other("injected settlement write failure"))
    }));
    let (release, pending) = oneshot::channel();
    let (sent, result) = oneshot::channel();
    assert!(handle.spawn_settlement(move |_| async move {
        pending.await.unwrap();
        sent.send(()).unwrap();
        Ok::<(), anyhow::Error>(())
    }));
    let drain = tokio::spawn(drain_official_tasks(tasks.close()));
    tokio::task::yield_now().await;
    assert!(!drain.is_finished());
    release.send(()).unwrap();
    assert_eq!(drain.await.unwrap(), 1);
    result.await.unwrap();
}

#[tokio::test]
async fn settlement_error_reaped_before_shutdown_is_still_reported_once() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    let (failed, failure) = oneshot::channel();
    assert!(handle.spawn_settlement(move |_| async move {
        failed.send(()).unwrap();
        Err::<(), _>(anyhow::anyhow!("early settlement write failure"))
    }));
    failure.await.unwrap();
    // 单线程运行时先完成失败任务，再通过登记新任务回收它。
    assert!(handle.spawn_settlement(|_| async { Ok::<(), anyhow::Error>(()) }));
    assert_eq!(tasks.0.lock().unwrap().failed_tasks, 1);
    assert_eq!(drain_official_tasks(tasks.close()).await, 1);
    assert_eq!(drain_official_tasks(tasks.close()).await, 0);
}

struct DropSignal(Option<oneshot::Sender<()>>);
impl Drop for DropSignal {
    fn drop(&mut self) {
        if let Some(sent) = self.0.take() {
            let _ = sent.send(());
        }
    }
}

#[tokio::test]
async fn dropping_the_task_owner_cancels_inflight_work_even_when_it_keeps_a_match_handle() {
    let tasks = OfficialTasks::default();
    let handle = ready(&tasks);
    let (started, running) = oneshot::channel();
    let (dropped, cancelled) = oneshot::channel();
    assert!(handle.spawn_settlement(|handle| async move {
        let _drop = DropSignal(Some(dropped));
        let _handle = handle;
        started.send(()).unwrap();
        std::future::pending::<()>().await;
    }));
    running.await.unwrap();
    drop(tasks);
    tokio::time::timeout(Duration::from_secs(1), cancelled)
        .await
        .unwrap()
        .unwrap();
    assert!(!handle.spawn_settlement(|_| async {}));
}

#[tokio::test]
async fn cancelling_drain_cancels_its_remaining_tasks() {
    let tasks = OfficialTasks::default();
    let (started, running) = oneshot::channel();
    let (dropped, cancelled) = oneshot::channel();
    assert!(ready(&tasks).spawn_settlement(|_| async move {
        let _drop = DropSignal(Some(dropped));
        started.send(()).unwrap();
        std::future::pending::<()>().await;
    }));
    running.await.unwrap();
    let drain = tokio::spawn(drain_official_tasks(tasks.close()));
    drain.abort();
    assert!(drain.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(1), cancelled)
        .await
        .unwrap()
        .unwrap();
}
