//! `chibio-web`: the web service (the UI and `/api/v2`).

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;

#[derive(Parser)]
#[command(version, about = "Chi.Bio OS web service: the web UI and /api/v2")]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "CHIBIO_LISTEN", default_value = "0.0.0.0:5000")]
    listen: SocketAddr,
    /// Socket directory: the manager's and the datalogger's sockets
    /// (default: $CHIBIO_SOCKET_DIR, else /tmp/chibio).
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    /// Serve the frontend from this directory instead of the copy embedded
    /// at build time (development: edit `web/` and reload).
    #[arg(long)]
    web_root: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // A log line that cannot be written is lost, not reported with `eprintln!`
    // (which panics when stderr fails too).
    tracing_subscriber::fmt()
        .log_internal_errors(false)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let socket_dir = chibio_manager::socket_dir(args.socket_dir.as_deref());
    let cfg = chibio_web::Config { web_root: args.web_root.clone(), ..chibio_web::Config::in_dir(&socket_dir) };
    let state = chibio_web::AppState::new(cfg);
    let app = chibio_web::router(state);
    let listener = tokio::net::TcpListener::bind(args.listen).await.with_context(|| format!("bind {}", args.listen))?;
    tracing::info!("chibio-web {} listening on {}, sockets in {}", env!("CARGO_PKG_VERSION"),
        args.listen, socket_dir.display());
    axum::serve(listener, app).with_graceful_shutdown(shutdown()).await?;
    Ok(())
}

async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}
