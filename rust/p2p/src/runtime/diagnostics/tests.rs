use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::time::Instant;

use super::{
    CONNECTION_LIMIT_REPORT_INTERVAL, ConnectionFrameDiagnostics, ConnectionLimitDiagnostics,
};

#[test]
fn connection_limit_rejections_are_aggregated_and_flushed() {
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
fn connection_limit_rejection_tail_is_reported_on_shutdown() {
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

#[test]
fn connection_limit_rejection_tail_can_be_reported_while_listener_is_idle() {
    let start = Instant::now();
    let mut diagnostics = ConnectionLimitDiagnostics {
        last_report: start,
        pending: 0,
    };

    assert_eq!(diagnostics.record_at(start), None);
    assert_eq!(
        diagnostics.report_due_at(start + CONNECTION_LIMIT_REPORT_INTERVAL),
        Some(1)
    );
    assert_eq!(diagnostics.finish(), None);
}

#[test]
fn connection_limit_counts_saturate_and_do_not_emit_empty_summaries() {
    assert_eq!(ConnectionLimitDiagnostics::new().finish(), None);
    let start = Instant::now();
    let mut diagnostics = ConnectionLimitDiagnostics {
        last_report: start,
        pending: u64::MAX,
    };
    assert_eq!(
        diagnostics.record_at(start + Duration::from_secs(1)),
        Some(u64::MAX)
    );
    assert_eq!(diagnostics.finish(), None);
}

#[test]
fn connection_frame_diagnostics_cap_samples_and_report_suppressed_count() {
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 9005));
    let mut diagnostics = ConnectionFrameDiagnostics::new(7, peer);

    for _ in 0..4 {
        diagnostics.record("binary");
    }
    diagnostics.record("json");
    diagnostics.record("binary");

    assert_eq!(diagnostics.finish(), Some(2));
}

#[test]
fn connection_frame_diagnostics_do_not_report_when_all_frames_are_sampled() {
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 9005));
    let mut diagnostics = ConnectionFrameDiagnostics::new(7, peer);

    diagnostics.record("json");

    assert_eq!(diagnostics.finish(), None);
}
