use tracing_subscriber::filter::LevelFilter;

pub(super) fn init() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let configured = std::env::var("RUST_LOG").ok();
    let (level, invalid) = resolve_filter(configured.as_deref());
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init()?;
    if invalid {
        tracing::error!(
            fallback = "error",
            "invalid RUST_LOG; using the default log filter"
        );
    }
    Ok(())
}

pub(super) fn resolve_filter(configured: Option<&str>) -> (LevelFilter, bool) {
    match configured.map(str::trim).filter(|value| !value.is_empty()) {
        None => (LevelFilter::ERROR, false),
        Some("error") => (LevelFilter::ERROR, false),
        Some("warn") => (LevelFilter::WARN, false),
        Some(_) => (LevelFilter::ERROR, true),
    }
}

#[cfg(test)]
#[path = "logging/tests.rs"]
mod tests;
