use std::{
    any::Any,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicUsize, Ordering},
};

use futures_util::FutureExt;

pub(super) fn combine(results: impl IntoIterator<Item = anyhow::Result<()>>) -> anyhow::Result<()> {
    let mut failures = results.into_iter().filter_map(Result::err);
    let Some(primary) = failures.next() else {
        return Ok(());
    };
    let additional: Vec<_> = failures.map(|error| format!("{error:#}")).collect();
    if additional.is_empty() {
        Err(primary)
    } else {
        Err(primary.context(format!("additional failures: {}", additional.join("; "))))
    }
}

pub(super) fn discard_panic(payload: Box<dyn Any + Send>) {
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        // 二次载荷仍可能递归 panic，不能再析构它而中断其余清理阶段。
        std::mem::forget(secondary);
    }
}

pub(super) async fn contain<T>(
    message: &'static str,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match AssertUnwindSafe(work).catch_unwind().await {
        Ok(result) => result,
        Err(payload) => {
            discard_panic(payload);
            Err(anyhow::anyhow!(message))
        }
    }
}

#[derive(Default)]
pub(super) struct CleanupFailures(AtomicUsize);

impl CleanupFailures {
    pub(super) fn record(&self) {
        let _ = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            });
    }

    pub(super) fn result(&self) -> anyhow::Result<()> {
        let count = self.0.load(Ordering::Relaxed);
        anyhow::ensure!(
            count == 0,
            "TURN transport cleanup failed in {count} call(s)"
        );
        Ok(())
    }
}
