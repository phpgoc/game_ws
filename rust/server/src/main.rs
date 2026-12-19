use std::process;

use runtime_common::init_server_logging;
use ws_common::run_game_registry_server_with_cli;

const SERVICE_NAME: &str = "ws";
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[tokio::main]
async fn main() {
    let logging = match init_server_logging(SERVICE_NAME, env!("CARGO_PKG_NAME")) {
        Ok(logging) => logging,
        Err(error) => {
            eprintln!("failed to initialize server logging: {error}");
            process::exit(2);
        }
    };
    let _logging_scope = logging.enter();

    if let Err(error) = run().await {
        ws_common::tracing::error!(error = %error, "ws server stopped with an error");
        eprintln!("{error:#}");
        process::exit(2);
    }
}

async fn run() -> anyhow::Result<()> {
    run_game_registry_server_with_cli(SERVICE_NAME, IDLE_TIMEOUT, ws_server::game_registry()?).await
}
