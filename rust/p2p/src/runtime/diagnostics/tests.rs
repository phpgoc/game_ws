use std::net::{Ipv4Addr, SocketAddr};

use super::ConnectionFrameDiagnostics;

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
