use std::process;

use ws_common::run_game_registry_server_with_cli;

const SERVICE_NAME: &str = "ws";
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{error:#}");
        process::exit(2);
    }
}

async fn run() -> anyhow::Result<()> {
    run_game_registry_server_with_cli(SERVICE_NAME, IDLE_TIMEOUT, ws_server::game_registry()?).await
}
