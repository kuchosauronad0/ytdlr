mod api;
mod config;
mod db;
mod error;
mod models;
mod scheduler;
mod state;
mod worker;
mod ytdlp;

use anyhow::{Context, Result};
use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{Html, IntoResponse},
    routing::get,
    Router,
};
use config::Config;
use state::AppStateInner;
use std::net::SocketAddr;
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

// The UI is baked into the binary, so the container needs no static volume and
// the image cannot drift out of sync with the API it talks to.
const INDEX_HTML: &str = include_str!("../static/index.html");
const APP_JS: &str = include_str!("../static/app.js");
const APP_CSS: &str = include_str!("../static/style.css");
const ICON_PNG: &[u8] = include_bytes!("../static/icon.png");

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_env("YTDLR_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let cfg = Config::load().context("loading configuration")?;

    for dir in [&cfg.video_dir(), &cfg.audio_dir(), &cfg.data_dir] {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("creating {}", dir.display()))?;
    }

    let pool = db::connect(&cfg.db_path()).await?;
    let state = AppStateInner::new(cfg.clone(), pool);

    let version = state.ytdlp.version().await;
    if version == "unavailable" {
        tracing::warn!(
            path = %cfg.ytdlp_path,
            "yt-dlp not found or not runnable; downloads will fail until it is installed"
        );
    } else {
        tracing::info!(version = %version, "yt-dlp ready");
    }

    if cfg.auto_update_ytdlp {
        match state.ytdlp.self_update().await {
            Ok(out) => tracing::info!("yt-dlp self-update: {}", out.lines().last().unwrap_or("")),
            Err(e) => tracing::warn!(error = %e, "yt-dlp self-update failed"),
        }
    }

    if cfg.api_key.as_deref().filter(|k| !k.is_empty()).is_none() {
        tracing::warn!("no api_key set: the UI and API are open to anyone who can reach this port");
    }

    worker::spawn(state.clone());
    scheduler::spawn(state.clone());

    let app = Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/style.css", get(app_css))
        .route("/icon.png", get(icon_png))
        .route("/healthz", get(healthz))
        .merge(api::router(state.clone()))
        .layer(TraceLayer::new_for_http());

    let addr: SocketAddr = cfg.bind.parse().with_context(|| {
        format!(
            "'{}' is not a valid bind address, expected host:port",
            cfg.bind
        )
    })?;

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;

    tracing::info!(%addr, downloads = %cfg.download_dir.display(), "ytdlr listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server error")?;

    tracing::info!("shutting down");
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn app_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/javascript; charset=utf-8"),
        )],
        APP_JS,
    )
}

async fn app_css() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/css; charset=utf-8"),
        )],
        APP_CSS,
    )
}

async fn icon_png() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/png")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        ICON_PNG,
    )
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("installing ctrl-c handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("installing SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
