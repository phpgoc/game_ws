use super::permission_lookup_failure;
use std::{
    io::Write,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        let logs = self.clone();
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || logs.clone())
            .finish()
    }

    fn output(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[test]
fn permission_lookup_logs_class_without_error_contents_and_fails_closed() {
    let logs = Logs::new();
    let _guard = tracing::subscriber::set_default(logs.subscriber());

    let private = "private-cache-endpoint-and-session-value";
    assert!(!permission_lookup_failure(data::error::DataError::Cache(
        private.repeat(128)
    )));
    assert!(!permission_lookup_failure(
        data::error::DataError::InvalidInput(private)
    ));

    let output = logs.output();
    assert!(output.contains("error_kind=\"cache\""), "{output}");
    assert!(output.contains("error_kind=\"invalid_input\""), "{output}");
    assert!(
        output.contains("P2P TURN permission lookup failed"),
        "{output}"
    );
    assert!(!output.contains(private), "{output}");
    assert!(output.len() < 512, "{output}");
}
