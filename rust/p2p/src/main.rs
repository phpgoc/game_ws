use std::process;

use p2p::server::{P2pServerListener, P2pShutdownSignal};
use tokio::sync::watch;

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

    let result = run_with_shutdown().await;
    #[cfg(feature = "official")]
    data::shutdown().await;
    if let Err(error) = result {
        #[cfg(feature = "official")]
        tracing::error!(error = %error, "p2p server stopped with an error");
        #[cfg(not(feature = "official"))]
        eprintln!("{error:#}");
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
