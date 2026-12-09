use super::*;
use std::process::Command;
use tokio_tungstenite::tungstenite::{Message, http::Response};
use tracing_subscriber::util::SubscriberInitExt;

const PROBE_ENV: &str = "P2P_TEST_TRANSPORT_DIAGNOSTIC_PROBE";
const TEST_NAME: &str = "runtime::transport_diagnostics::tests::connection_logs_omit_payloads_and_context_in_both_builds";
const PRIVATE_MARKER: &str = "simulated-private-transport-content";

fn emit_errors() {
    let peer = "127.0.0.1:9005".parse().unwrap();
    let private = format!("{PRIVATE_MARKER}\nforged-log-line\n").repeat(4096);
    let errors = [
        WebSocketError::Utf8(private.clone()),
        WebSocketError::Io(std::io::Error::other(private.clone())),
        WebSocketError::WriteBufferFull(Box::new(Message::Text(private.clone().into()))),
        WebSocketError::Http(Box::new(
            Response::builder()
                .status(400)
                .header("x-private-token", PRIVATE_MARKER)
                .body(Some(private.as_bytes().to_vec()))
                .unwrap(),
        )),
    ];
    for error in errors {
        connection_failed(
            23,
            peer,
            &anyhow::Error::new(error).context(private.clone()),
        );
    }
    connection_failed(23, peer, &anyhow::anyhow!(private.clone()));
    let timeout = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
                .await
                .unwrap_err()
        });
    connection_failed(23, peer, &anyhow::Error::new(timeout).context(private));
}

#[test]
fn connection_logs_omit_payloads_and_context_in_both_builds() {
    if std::env::var(PROBE_ENV).as_deref() == Ok("emit") {
        let _guard = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
            .with_writer(std::io::stderr)
            .finish()
            .set_default();
        emit_errors();
        return;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(PROBE_ENV, "emit")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "transport diagnostic subprocess failed"
    );
    let logs = String::from_utf8(output.stderr).unwrap();
    assert!(
        !logs.contains(PRIVATE_MARKER),
        "transport contents must never be logged"
    );
    assert!(
        !logs.contains("forged-log-line"),
        "multiline error context must never be logged"
    );
    assert!(
        logs.len() < 4096,
        "transport diagnostics must not grow with their payloads"
    );
    assert!(logs.contains("127.0.0.1:9005"));
    for category in [
        "utf8",
        "io",
        "write_buffer_full",
        "http",
        "other",
        "handshake_timeout",
    ] {
        assert!(
            logs.contains(category),
            "missing error classification: {category}"
        );
    }
}
