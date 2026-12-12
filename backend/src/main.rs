use epl_studio_backend::{build_router, config::AppConfig, spawn_background_tasks, state::AppState};
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("epl_studio_backend=info,tower_http=warn"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let config = AppConfig::load();
    let port = config.port;
    let mode_label = match &config.vite_dev_url {
        Some(url) => format!("dev-proxy -> {url}"),
        None => format!("static -> {}", config.dist_dir.display()),
    };

    let state = AppState::new(config);
    spawn_background_tasks(state.clone());

    let app = build_router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("Failed to bind {addr}: {e}"));

    tracing::info!("EPL Studio Rust server running on http://localhost:{port} ({mode_label})");
    println!("Server running on http://localhost:{port}");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .expect("Axum server exited with error");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Shutdown signal received, stopping EPL Studio Rust server...");
}
