mod api;
mod auth;
mod config;
mod db;
mod error;
mod models;
mod paths;
mod scheduler;
mod state;
mod worker;
mod ytdlp;

use anyhow::{Context, Result};
use axum::extract::State;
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

    // Prove every directory is writable up front: a permission problem found
    // here names the uid and the fix, instead of surfacing later as an opaque
    // SQLite or yt-dlp failure.
    for dir in [&cfg.video_dir(), &cfg.audio_dir(), &cfg.data_dir] {
        paths::prepare_dir(dir).await?;
    }

    let pool = db::connect(&cfg.db_path(), &cfg.sqlite_journal_mode).await?;

    // Authentication is mandatory: an instance that silently ran open to the
    // world would be worse than one that refuses to boot.
    let oidc_settings = cfg.oidc()?;
    api::auth::preflight(&oidc_settings)?;
    let oidc = std::sync::Arc::new(auth::oidc::Oidc::new(oidc_settings.clone())?);

    let state = AppStateInner::with_oidc(cfg.clone(), pool, Some(oidc));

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

    tracing::info!(
        issuer = %oidc_settings.issuer,
        redirect = %oidc_settings.redirect_url,
        admin_group = %oidc_settings.admin_group,
        "authentication configured"
    );

    // Expired sessions are pruned at boot and then daily.
    {
        let pool = state.pool.clone();
        tokio::spawn(async move {
            loop {
                match auth::session::purge_expired(&pool).await {
                    Ok(n) if n > 0 => tracing::info!(count = n, "purged expired sessions"),
                    Err(e) => tracing::warn!(error = %e, "purging sessions failed"),
                    _ => {}
                }
                tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
            }
        });
    }

    worker::spawn(state.clone());
    scheduler::spawn(state.clone());

    let shell = Router::new()
        .route("/", get(index))
        .with_state(state.clone());

    let app = Router::new()
        .merge(shell)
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

async fn index(State(state): State<state::AppState>) -> Html<String> {
    Html(state.index_html.clone())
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
