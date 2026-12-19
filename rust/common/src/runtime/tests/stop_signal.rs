use super::*;
use crate::runtime::StopSignal;
use futures_util::FutureExt;

#[tokio::test]
async fn false_stop_updates_do_not_complete_waiters() {
    let (stop, receiver) = watch::channel(false);
    let mut signal = StopSignal::new(receiver);
    assert!(signal.stopped().now_or_never().is_none());
    for _ in 0..3 {
        stop.send(false).unwrap();
        assert!(
            signal.stopped().now_or_never().is_none(),
            "a false status update must not stop the runtime"
        );
    }
    stop.send(true).unwrap();
    assert!(signal.stopped().now_or_never().is_some());
}

#[tokio::test]
async fn dropping_controller_after_false_updates_completes_all_waiters() {
    let (stop, receiver) = watch::channel(false);
    let mut first = StopSignal::new(receiver);
    let mut second = first.clone();
    stop.send(false).unwrap();
    assert!(first.stopped().now_or_never().is_none());
    assert!(second.stopped().now_or_never().is_none());
    drop(stop);
    assert!(first.stopped().now_or_never().is_some());
    assert!(second.stopped().now_or_never().is_some());
}

#[tokio::test]
async fn internal_stop_request_reaches_connection_signal_clones() {
    let (stop, signal) = crate::runtime::runtime_stop_channel();
    let signal = signal.with_internal_stop(stop);
    let mut connection_signal = signal.clone();

    signal.request_stop();

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        connection_signal.stopped(),
    )
    .await
    .expect("internal stop reaches existing connection tasks");
}
