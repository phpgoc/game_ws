#[cfg(not(any(feature = "official_server", feature = "ws_server", feature = "p2p")))]
compile_error!("enable exactly one Android server feature: official_server, ws_server, or p2p");

#[cfg(any(
    all(feature = "official_server", feature = "ws_server"),
    all(feature = "official_server", feature = "p2p"),
    all(feature = "ws_server", feature = "p2p"),
))]
compile_error!("enable only one Android server feature");

#[cfg(any(feature = "official_server", feature = "ws_server"))]
async fn run_game_runtime(
    listen_addr: String,
    signal: ws_common::StopSignal,
    ready: std::sync::mpsc::SyncSender<ws_common::RuntimeStats>,
) -> anyhow::Result<ws_common::RuntimeStats> {
    #[cfg(feature = "official_server")]
    let registry = ws_official_server::game_registry()?;
    #[cfg(feature = "official_server")]
    let service_name = "official";
    #[cfg(all(feature = "ws_server", not(feature = "official_server")))]
    let registry = ws_server::game_registry()?;
    #[cfg(all(feature = "ws_server", not(feature = "official_server")))]
    let service_name = "ws";
    let config = ws_common::RuntimeConfig {
        service_name,
        listen_addr,
        idle_timeout: std::time::Duration::from_secs(120),
        heartbeat_interval: std::time::Duration::from_secs(20),
    };
    ws_common::run_multi_game_runtime_until_stopped_with_ready(config, registry, signal, ready)
        .await
}

#[cfg(any(feature = "official_server", feature = "ws_server"))]
ws_common::android_server_jni!(
    stats = ws_common::RuntimeStats,
    run = run_game_runtime,
    client_count = |stats: ws_common::RuntimeStats| async move { stats.client_count().await },
    room_count = |stats: ws_common::RuntimeStats| async move { stats.room_count().await },
);

#[cfg(all(feature = "p2p", not(target_os = "android")))]
compile_error!("the p2p Android server bridge must be built for an Android target");

#[cfg(all(feature = "p2p", target_os = "android"))]
ws_common::android_server_jni!(
    stats = p2p::runtime::P2pRuntimeStats,
    run = p2p::server::run_p2p_android_runtime_until_stopped_with_ready,
    client_count = |stats: p2p::runtime::P2pRuntimeStats| async move { stats.client_count() },
    room_count = |stats: p2p::runtime::P2pRuntimeStats| async move { stats.room_count().await },
);
