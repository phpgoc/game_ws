use super::*;

#[test]
fn classifies_only_typed_operational_failures() {
    for (error, expected) in [
        (
            turn::Error::from(std::io::Error::new(ErrorKind::TimedOut, "private timeout")),
            RequestFailure::Timeout,
        ),
        (
            turn::Error::Util(util::Error::from(std::io::Error::new(
                ErrorKind::TimedOut,
                "private nested timeout",
            ))),
            RequestFailure::Timeout,
        ),
        (
            turn::Error::Util(util::Error::ErrTimeout),
            RequestFailure::Timeout,
        ),
        (
            turn::Error::from(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "private I/O",
            )),
            RequestFailure::Io,
        ),
        (
            turn::Error::Util(util::Error::from(std::io::Error::new(
                ErrorKind::ConnectionReset,
                "private nested I/O",
            ))),
            RequestFailure::Io,
        ),
        (turn::Error::ErrFailedWriteSocket, RequestFailure::Write),
        (turn::Error::ErrFailedToSendError, RequestFailure::Write),
        (turn::Error::ErrShortWrite, RequestFailure::Write),
        (
            turn::Error::ErrMaxRetriesExceeded,
            RequestFailure::RelayCapacity,
        ),
        (
            turn::Error::Util(util::Error::ErrPortSpaceExhausted),
            RequestFailure::RelayCapacity,
        ),
    ] {
        assert_eq!(classify(&error), Some(expected));
    }
}

#[test]
fn invalid_packets_authentication_and_untyped_errors_are_not_operational_failures() {
    for error in [
        turn::Error::ErrFailedToDecodeStun,
        turn::Error::ErrUnexpectedClass,
        turn::Error::ErrNoSuchUser,
        turn::Error::ErrNoPermission,
        turn::Error::ErrNoAllocationFound,
        turn::Error::ErrNoSuchChannelBind,
        turn::Error::ErrDuplicatedNonce,
        turn::Error::Other("private-client-content".repeat(1_000)),
        turn::Error::Util(util::Error::Other("private-client-content".into())),
        turn::Error::Util(util::Error::from_std(std::io::Error::other(
            "private-client-content",
        ))),
    ] {
        let mut diagnostics = RequestDiagnostics::new();
        diagnostics.record(&error);
        assert_eq!(classify(&error), None);
        assert_eq!(diagnostics.pending, FailureCounts::default());
    }
    let error = stun::message::Message::default().decode().unwrap_err();
    assert_eq!(classify(&turn::Error::Stun(error)), None);
}

#[test]
fn bursts_are_aggregated_at_most_once_per_interval_without_catch_up() {
    let mut diagnostics = RequestDiagnostics::new();
    let start = diagnostics.last_report;
    for _ in 0..10_000 {
        diagnostics.record(&turn::Error::Util(util::Error::ErrTimeout));
    }
    diagnostics.record(&turn::Error::ErrShortWrite);
    assert!(
        diagnostics
            .take_due(start + REPORT_INTERVAL - Duration::from_nanos(1))
            .is_none()
    );
    assert_eq!(
        diagnostics.take_due(start + REPORT_INTERVAL),
        Some(FailureCounts {
            timeouts: 10_000,
            write_failures: 1,
            ..Default::default()
        })
    );
    diagnostics.record(&turn::Error::ErrMaxRetriesExceeded);
    diagnostics.record_request_quota_rejection();
    diagnostics.record_receive_reset();
    diagnostics.record_receive_reset();
    assert_eq!(diagnostics.pending.udp_receive_resets, 2);
    assert!(diagnostics.take_due(start + REPORT_INTERVAL).is_none());
    // 长时间没有执行维护也只输出一份汇总，不为错过的每个周期补日志。
    let later = start + REPORT_INTERVAL * 20;
    assert_eq!(
        diagnostics.take_due(later),
        Some(FailureCounts {
            relay_capacity_failures: 1,
            request_quota_rejections: 1,
            udp_receive_resets: 2,
            ..Default::default()
        })
    );
    assert!(diagnostics.take_due(later).is_none());
    assert_eq!(diagnostics.pending, FailureCounts::default());
}

#[test]
fn counters_saturate_and_tail_can_be_flushed_only_once() {
    let mut counts = FailureCounts {
        timeouts: u64::MAX,
        io_failures: u64::MAX,
        write_failures: u64::MAX,
        relay_capacity_failures: u64::MAX,
        request_quota_rejections: u64::MAX,
        udp_receive_resets: u64::MAX,
    };
    for failure in [
        RequestFailure::Timeout,
        RequestFailure::Io,
        RequestFailure::Write,
        RequestFailure::RelayCapacity,
    ] {
        counts.record(failure);
    }
    assert_eq!(counts.timeouts, u64::MAX);
    assert_eq!(counts.io_failures, u64::MAX);
    assert_eq!(counts.write_failures, u64::MAX);
    assert_eq!(counts.relay_capacity_failures, u64::MAX);
    counts.record_request_quota_rejection();
    assert_eq!(counts.request_quota_rejections, u64::MAX);
    counts.record_receive_reset();
    assert_eq!(counts.udp_receive_resets, u64::MAX);
    assert!(counts.take().is_some());
    assert!(counts.take().is_none());
}

#[cfg(feature = "official")]
#[test]
fn reports_only_counts_and_flushes_the_remaining_failures() {
    let logs = capture::Logs::new();
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    let mut diagnostics = RequestDiagnostics::new();
    diagnostics.record(&turn::Error::from(std::io::Error::other(
        "private-credential\nforged-log-line",
    )));
    diagnostics.record_receive_reset();
    diagnostics.record_request_quota_rejection();
    diagnostics.record(&turn::Error::Other("private-credential".repeat(100)));
    assert!(logs.output().is_empty());
    diagnostics.finish();
    let output = logs.output();
    assert_eq!(output.matches("embedded TURN request failures").count(), 1);
    assert!(output.contains("io_failures=1"));
    assert!(output.contains("udp_receive_resets=1"));
    assert!(output.contains("request_quota_rejections=1"));
    assert!(!output.contains("private-credential"));
    assert!(!output.contains("forged-log-line"));
    assert!(output.len() < 512);
    RequestDiagnostics::new().finish();
    assert_eq!(
        output,
        logs.output(),
        "healthy shutdown must not add a warning"
    );
}

#[cfg(feature = "official")]
pub(crate) mod capture {
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };

    #[derive(Clone)]
    pub(crate) struct Logs(Arc<Mutex<Vec<u8>>>);

    impl Logs {
        pub(crate) fn new() -> Self {
            Self(Arc::new(Mutex::new(Vec::new())))
        }

        pub(crate) fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
            let logs = self.clone();
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || logs.clone())
                .finish()
        }

        pub(crate) fn output(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
