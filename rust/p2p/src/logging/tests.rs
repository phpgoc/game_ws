use tracing_subscriber::filter::LevelFilter;

use super::{init, resolve_filter};
use std::process::Command;

#[test]
fn server_logging_defaults_to_error_and_accepts_only_error_or_warn() {
    assert_eq!(resolve_filter(None), (LevelFilter::ERROR, false));
    assert_eq!(resolve_filter(Some("  ")), (LevelFilter::ERROR, false));
    assert_eq!(resolve_filter(Some("error")), (LevelFilter::ERROR, false));
    assert_eq!(resolve_filter(Some("warn")), (LevelFilter::WARN, false));

    for unsupported in ["off", "info", "debug", "trace", "warn,p2p=debug"] {
        assert_eq!(
            resolve_filter(Some(unsupported)),
            (LevelFilter::ERROR, true),
            "unsupported filter must fall back to error: {unsupported}"
        );
    }
}

#[test]
fn server_logging_process_enforces_the_filter_and_recovers_from_off() {
    const CHILD_ENV: &str = "P2P_LOGGING_FILTER_PROBE";
    if let Ok(filter) = std::env::var(CHILD_ENV) {
        init().expect("initialize public P2P logging");
        tracing::trace!("trace probe");
        tracing::debug!("debug probe");
        tracing::info!("info probe");
        tracing::warn!("warn probe");
        tracing::error!("error probe");
        assert!(matches!(filter.as_str(), "off" | "warn"));
        return;
    }

    for (filter, expect_warn, expect_fallback) in [("off", false, true), ("warn", true, false)] {
        let output = Command::new(std::env::current_exe().expect("resolve test executable"))
            .args([
                "--exact",
                "logging::tests::server_logging_process_enforces_the_filter_and_recovers_from_off",
                "--nocapture",
            ])
            .env(CHILD_ENV, filter)
            .env("RUST_LOG", filter)
            .output()
            .expect("run isolated logging probe");
        assert!(
            output.status.success(),
            "logging probe failed: {:?}",
            output
        );
        let logs = String::from_utf8(output.stderr).expect("logging output is UTF-8");
        assert!(
            logs.contains("error probe"),
            "ERROR must be recorded: {logs}"
        );
        assert_eq!(logs.contains("warn probe"), expect_warn, "{logs}");
        assert!(
            !logs.contains("info probe"),
            "INFO must be filtered: {logs}"
        );
        assert!(
            !logs.contains("debug probe"),
            "DEBUG must be filtered: {logs}"
        );
        assert!(
            !logs.contains("trace probe"),
            "TRACE must be filtered: {logs}"
        );
        assert_eq!(
            logs.contains("invalid RUST_LOG; using the default log filter"),
            expect_fallback,
            "{logs}"
        );
    }
}
