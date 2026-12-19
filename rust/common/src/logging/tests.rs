use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use tracing_subscriber::filter::LevelFilter;

use super::resolve_filter;

#[derive(Clone)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture(configured: Option<&str>) -> (String, bool) {
    let output = Arc::new(Mutex::new(Vec::new()));
    let make_writer = {
        let output = Arc::clone(&output);
        move || SharedBuffer(Arc::clone(&output))
    };
    let (level, invalid) = resolve_filter(configured);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .without_time()
        .with_ansi(false)
        .with_writer(make_writer)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::debug!("debug probe");
        tracing::info!("info probe");
        tracing::warn!("warn probe");
        tracing::error!("error probe");
    });
    let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    (logs, invalid)
}

#[test]
fn standalone_server_logs_default_to_error_and_can_enable_warn() {
    let (logs, invalid) = capture(None);
    assert!(!invalid);
    assert!(!logs.contains("warn probe"));
    assert!(!logs.contains("info probe"));
    assert!(logs.contains("error probe"));

    let (logs, invalid) = capture(Some("warn"));
    assert!(!invalid);
    assert!(logs.contains("warn probe"));
    assert!(logs.contains("error probe"));
    assert!(!logs.contains("info probe"));
}

#[test]
fn standalone_server_rejects_custom_and_off_filters() {
    for configured in ["off", "info", "debug", "warn,p2p=debug"] {
        let (logs, invalid) = capture(Some(configured));
        assert!(invalid, "{configured}");
        assert!(!logs.contains("warn probe"), "{configured}");
        assert!(logs.contains("error probe"), "{configured}");
    }
    assert_eq!(
        resolve_filter(Some("  error ")),
        (LevelFilter::ERROR, false)
    );
}
