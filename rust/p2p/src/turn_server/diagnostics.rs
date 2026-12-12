use std::{io::ErrorKind, time::Duration};

use tokio::time::Instant;

const REPORT_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RequestFailure {
    Timeout,
    Io,
    Write,
    RelayCapacity,
}

// 依赖错误可能携带凭证或客户端原文。只识别运行故障的类型，不能格式化错误。
fn classify(error: &turn::Error) -> Option<RequestFailure> {
    match error {
        turn::Error::Io(error) => Some(classify_io(error.0.kind())),
        turn::Error::Util(util::Error::Io(error)) => Some(classify_io(error.0.kind())),
        turn::Error::Util(util::Error::ErrTimeout) => Some(RequestFailure::Timeout),
        turn::Error::ErrFailedWriteSocket
        | turn::Error::ErrFailedToSendError
        | turn::Error::ErrShortWrite => Some(RequestFailure::Write),
        turn::Error::ErrMaxRetriesExceeded
        | turn::Error::Util(util::Error::ErrPortSpaceExhausted) => {
            Some(RequestFailure::RelayCapacity)
        }
        // 解码失败、认证拒绝、没有 allocation/permission 等均为正常拒绝。
        _ => None,
    }
}

fn classify_io(kind: ErrorKind) -> RequestFailure {
    if kind == ErrorKind::TimedOut {
        RequestFailure::Timeout
    } else {
        RequestFailure::Io
    }
}

#[derive(Default, Debug, Eq, PartialEq)]
struct FailureCounts {
    timeouts: u64,
    io_failures: u64,
    write_failures: u64,
    relay_capacity_failures: u64,
    request_quota_rejections: u64,
    udp_receive_resets: u64,
}

impl FailureCounts {
    fn record_receive_reset(&mut self) {
        self.udp_receive_resets = self.udp_receive_resets.saturating_add(1);
    }

    fn record_request_quota_rejection(&mut self) {
        self.request_quota_rejections = self.request_quota_rejections.saturating_add(1);
    }

    fn record(&mut self, failure: RequestFailure) {
        let count = match failure {
            RequestFailure::Timeout => &mut self.timeouts,
            RequestFailure::Io => &mut self.io_failures,
            RequestFailure::Write => &mut self.write_failures,
            RequestFailure::RelayCapacity => &mut self.relay_capacity_failures,
        };
        *count = count.saturating_add(1);
    }

    fn take(&mut self) -> Option<Self> {
        if *self == Self::default() {
            None
        } else {
            Some(std::mem::take(self))
        }
    }
}

pub(super) struct RequestDiagnostics {
    last_report: Instant,
    pending: FailureCounts,
}

impl RequestDiagnostics {
    pub(super) fn new() -> Self {
        Self {
            last_report: Instant::now(),
            pending: FailureCounts::default(),
        }
    }

    pub(super) fn record(&mut self, error: &turn::Error) {
        if let Some(failure) = classify(error) {
            self.pending.record(failure);
            self.report_if_due();
        }
    }

    pub(super) fn record_receive_reset(&mut self) {
        self.pending.record_receive_reset();
        self.report_if_due();
    }

    pub(super) fn record_request_quota_rejection(&mut self) {
        self.pending.record_request_quota_rejection();
        self.report_if_due();
    }

    pub(super) fn report_if_due(&mut self) {
        if let Some(counts) = self.take_due(Instant::now()) {
            report(counts);
        }
    }

    fn take_due(&mut self, now: Instant) -> Option<FailureCounts> {
        if now.saturating_duration_since(self.last_report) < REPORT_INTERVAL {
            return None;
        }
        let counts = self.pending.take()?;
        self.last_report = now;
        Some(counts)
    }

    pub(super) fn finish(mut self) {
        if let Some(counts) = self.pending.take() {
            report(counts);
        }
    }
}

fn report(counts: FailureCounts) {
    #[cfg(feature = "official")]
    tracing::warn!(
        target: "lan_game_transport",
        timeouts = counts.timeouts,
        io_failures = counts.io_failures,
        write_failures = counts.write_failures,
        relay_capacity_failures = counts.relay_capacity_failures,
        request_quota_rejections = counts.request_quota_rejections,
        udp_receive_resets = counts.udp_receive_resets,
        "embedded TURN request failures"
    );
    #[cfg(not(feature = "official"))]
    eprintln!(
        "embedded TURN request failures: timeouts={}, io_failures={}, write_failures={}, relay_capacity_failures={}, request_quota_rejections={}, udp_receive_resets={}",
        counts.timeouts,
        counts.io_failures,
        counts.write_failures,
        counts.relay_capacity_failures,
        counts.request_quota_rejections,
        counts.udp_receive_resets
    );
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "official"))]
pub(super) use tests::capture::Logs;
