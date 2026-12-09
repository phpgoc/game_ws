use std::time::{Duration, Instant};

use super::ConnectionLimitDiagnostics;

#[test]
fn connection_limit_rejections_are_reported_at_most_once_per_interval() {
    let start = Instant::now();
    let mut diagnostics = ConnectionLimitDiagnostics {
        last_report: start,
        pending: 0,
    };

    assert_eq!(diagnostics.record_at(start), None);
    assert_eq!(
        diagnostics.record_at(start + Duration::from_millis(500)),
        None
    );
    assert_eq!(
        diagnostics.record_at(start + Duration::from_secs(1)),
        Some(3)
    );
    assert_eq!(
        diagnostics.record_at(start + Duration::from_millis(1_500)),
        None
    );
    assert_eq!(diagnostics.finish(), Some(1));
}

#[test]
fn connection_limit_rejections_without_a_full_interval_are_flushed_on_shutdown() {
    let start = Instant::now();
    let mut diagnostics = ConnectionLimitDiagnostics {
        last_report: start,
        pending: 0,
    };

    assert_eq!(diagnostics.record_at(start), None);
    assert_eq!(
        diagnostics.record_at(start + Duration::from_millis(1)),
        None
    );
    assert_eq!(diagnostics.finish(), Some(2));
}
