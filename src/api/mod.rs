pub mod downloads;
pub mod files;
pub mod subscriptions;

use crate::error::AppError;
use crate::state::{AppState, Event};
use axum::{
    extract::State,
    http::{header, Request, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, patch, post},
    Json, Router,
};
use base64::Engine;
use futures::stream::Stream;
use serde_json::json;
use std::convert::Infallible;
use subtle::ConstantTimeEq;

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/stats", get(stats))
        .route("/probe", get(downloads::probe))
        .route("/downloads", get(downloads::list).post(downloads::create))
        .route("/downloads/clear", post(downloads::clear))
        .route("/downloads/:id", delete(downloads::remove))
        .route("/downloads/:id/retry", post(downloads::retry))
        .route("/downloads/:id/cancel", post(downloads::cancel))
        .route(
            "/subscriptions",
            get(subscriptions::list).post(subscriptions::create),
        )
        .route(
            "/subscriptions/:id",
            patch(subscriptions::update).delete(subscriptions::remove),
        )
        .route("/subscriptions/:id/poll", post(subscriptions::poll_now))
        .route("/library", get(files::library))
        .route("/events", get(events))
        .route("/ytdlp/update", post(update_ytdlp))
        .with_state(state.clone());

    // Media streaming lives outside /api so <video> tags get a clean URL.
    let media = Router::new()
        .route("/*path", get(files::serve).delete(files::delete_file))
        .with_state(state.clone());

    Router::new()
        .nest("/api", api)
        .nest("/media", media)
        .layer(middleware::from_fn_with_state(state, auth))
}

/// Optional shared-secret auth. Accepts a Bearer token, an `X-Api-Key` header,
/// or HTTP basic auth (any username) so a browser can prompt for it.
async fn auth(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let Some(expected) = state.cfg.api_key.as_deref().filter(|k| !k.is_empty()) else {
        return next.run(req).await;
    };

    let headers = req.headers();
    let presented: Option<String> = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
            if let Some(tok) = auth.strip_prefix("Bearer ") {
                return Some(tok.trim().to_string());
            }
            if let Some(b64) = auth.strip_prefix("Basic ") {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(b64.trim())
                    .ok()?;
                let decoded = String::from_utf8(raw).ok()?;
                // "user:password" — the password carries the key.
                return Some(decoded.split_once(':')?.1.to_string());
            }
            None
        })
        .or_else(|| {
            // Allows <video src> and download links, which cannot set headers.
            req.uri()
                .query()
                .and_then(|q| url_query_value(q, "api_key"))
        });

    let ok = presented
        .as_deref()
        .map(|p| p.as_bytes().ct_eq(expected.as_bytes()).into())
        .unwrap_or(false);

    if ok {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"ytdlr\"")],
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response()
    }
}

fn url_query_value(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return urlencoding::decode(v).ok().map(|c| c.into_owned());
        }
    }
    None
}

async fn stats(State(state): State<AppState>) -> Result<impl IntoResponse, AppError> {
    let count = |status: &'static str| {
        let pool = state.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM downloads WHERE status = ?1")
                .bind(status)
                .fetch_one(&pool)
                .await
                .unwrap_or(0)
        }
    };

    let (queued, running, done, error) = tokio::join!(
        count("queued"),
        count("running"),
        count("done"),
        count("error")
    );
    let subscriptions = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM subscriptions")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);

    Ok(Json(crate::models::Stats {
        queued,
        running,
        done,
        error,
        subscriptions,
        ytdlp_version: state.ytdlp.version().await,
    }))
}

async fn update_ytdlp(State(state): State<AppState>) -> Result<impl IntoResponse, AppError> {
    // Surface the reason: a generic 500 would hide the actionable message
    // about the binary being read-only inside a container image.
    let out = state
        .ytdlp
        .self_update()
        .await
        .map_err(|e| AppError::Conflict(e.to_string()))?;
    Ok(Json(json!({ "output": out })))
}

/// Server-sent events: progress ticks and coarse "something changed" nudges.
async fn events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let mut rx = state.events.subscribe();
    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if let Ok(data) = serde_json::to_string(&ev) {
                        yield Ok(SseEvent::default().data(data));
                    }
                }
                // A slow client that fell behind just resyncs via a refresh.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Ok(data) = serde_json::to_string(&Event::Changed) {
                        yield Ok(SseEvent::default().data(data));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}
