use std::process;

const SERVICE_NAME: &str = "official";
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[cfg(feature = "official")]
use official_game_ai::{data, landlord, runtime_common};

#[tokio::main]
pub async fn main() {
    #[cfg(feature = "official")]
    let logging = match runtime_common::init_server_logging(SERVICE_NAME, env!("CARGO_PKG_NAME")) {
        Ok(logging) => logging,
        Err(error) => {
            eprintln!("failed to initialize server logging: {error}");
            process::exit(2);
        }
    };
    #[cfg(feature = "official")]
    let _logging_scope = logging.enter();
    #[cfg(not(feature = "official"))]
    if let Err(error) = ws_common::init_server_logging(SERVICE_NAME) {
        eprintln!("failed to initialize server logging: {error}");
        process::exit(2);
    }

    let result = run_with_shutdown().await;
    if let Err(error) = result {
        ws_common::tracing::error!(error = %error, "official server stopped with an error");
        eprintln!("{error:#}");
        process::exit(2);
    }
}

async fn run_with_shutdown() -> anyhow::Result<()> {
    let shutdown = ws_common::RuntimeShutdownSignal::new()?;
    let (stop, signal) = ws_common::runtime_stop_channel();
    shutdown
        .run_until_shutdown(Box::pin(run(signal)), stop)
        .await
}

async fn run(signal: ws_common::StopSignal) -> anyhow::Result<()> {
    let listener =
        ws_common::GameRegistryListener::bind_with_cli(SERVICE_NAME, IDLE_TIMEOUT).await?;
    #[cfg(not(feature = "official"))]
    return listener
        .run_until_stopped(crate::game_registry()?, signal)
        .await
        .map(|_| ());

    #[cfg(feature = "official")]
    {
        let context = data::DataContext::connect(&data::config::DataConfig::from_env()?).await?;
        let result = async {
            context
                .scope(Box::pin(data::service::game_match::recovery::start(
                    runtime_common::runtime_dir()?,
                )))
                .await??;
            // 模型加载失败时由各游戏沿用自己的 fallback，不能阻止统一服务启动。
            let _ = landlord::ai::initialize_play_model();
            let _ = landlord::ai::initialize_bid_model();
            listener
                .run_until_stopped(crate::game_registry(context.clone())?, signal)
                .await
                .map(|_| ())
        }
        .await;
        context.close().await;
        result
    }
}
