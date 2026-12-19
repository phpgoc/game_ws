use std::{env, error::Error};

use tracing_subscriber::filter::LevelFilter;

pub fn init_server_logging(service: &'static str) -> Result<(), Box<dyn Error + Send + Sync>> {
    let configured = env::var("RUST_LOG").ok();
    let (level, invalid) = resolve_filter(configured.as_deref());
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init()?;
    if invalid {
        tracing::error!(
            service,
            fallback = "error",
            "invalid RUST_LOG; using the default log filter"
        );
    }
    Ok(())
}

fn resolve_filter(configured: Option<&str>) -> (LevelFilter, bool) {
    match configured.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some("error") => (LevelFilter::ERROR, false),
        Some("warn") => (LevelFilter::WARN, false),
        Some(_) => (LevelFilter::ERROR, true),
    }
}

#[cfg(test)]
#[path = "logging/tests.rs"]
mod tests;
