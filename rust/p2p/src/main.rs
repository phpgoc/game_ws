use std::process;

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

    if let Err(error) = p2p::server::run_p2p_server_with_cli().await {
        tracing::error!(error = %error, "p2p server stopped with an error");
        process::exit(2);
    }
}
