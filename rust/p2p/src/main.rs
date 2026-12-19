use std::process;

use p2p::server::{P2pServerListener, P2pShutdownSignal};
use tokio::sync::watch;

#[cfg(not(feature = "official"))]
mod logging;

#[tokio::main]
async fn main() {
    #[cfg(feature = "official")]
    let logging = match runtime_common::init_server_logging("p2p", env!("CARGO_PKG_NAME")) {
        Ok(logging) => logging,
        Err(error) => {
            eprintln!("failed to initialize server logging: {error}");
            process::exit(2);
        }
    };
    #[cfg(feature = "official")]
    let _logging_scope = logging.enter();
    #[cfg(not(feature = "official"))]
    if let Err(error) = logging::init() {
        eprintln!("failed to initialize P2P server logging: {error}");
        process::exit(2);
    }

    let result = run_with_shutdown().await;
    #[cfg(feature = "official")]
    data::shutdown().await;
    if let Err(error) = result {
        tracing::error!(error = %error, "p2p server stopped with an error");
        process::exit(2);
    }
}

async fn run_with_shutdown() -> anyhow::Result<()> {
    let shutdown = P2pShutdownSignal::new()?;
    let (stop, signal) = watch::channel(false);
    shutdown
        .run_until_shutdown(Box::pin(run(signal)), stop)
        .await
}

async fn run(signal: watch::Receiver<bool>) -> anyhow::Result<()> {
    let listener = P2pServerListener::bind_with_cli().await?;
    #[cfg(feature = "official")]
    data::init().await?;

    listener.run_until_stopped(signal).await.map(|_| ())
}
