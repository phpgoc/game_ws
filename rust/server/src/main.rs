use std::process;

use ws_common::{init_server_logging, run_game_registry_server_with_cli};

const SERVICE_NAME: &str = "ws";
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[tokio::main]
async fn main() {
    if let Err(error) = init_server_logging(SERVICE_NAME) {
        eprintln!("failed to initialize server logging: {error}");
        process::exit(2);
    }

    if let Err(error) = run().await {
        ws_common::tracing::error!(error = %error, "ws server stopped with an error");
        eprintln!("{error:#}");
        process::exit(2);
    }
}

async fn run() -> anyhow::Result<()> {
    run_game_registry_server_with_cli(SERVICE_NAME, IDLE_TIMEOUT, ws_server::game_registry()?).await
}
