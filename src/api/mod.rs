pub mod auth;
pub mod downloads;
pub mod files;
pub mod subscriptions;

use crate::auth::Identity;
use crate::error::AppError;
use crate::state::{AppState, Event};
use axum::{
    extract::State,
    middleware,
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse,
    },
    routing::{delete, get, patch, post},
    Json, Router,
};
use futures::stream::Stream;
use serde_json::json;
use std::convert::Infallible;

pub fn router(state: AppState) -> Router {
    // Open: the UI needs to discover whether login is configured, and the
    // login round trip itself cannot be authenticated.
    let public = Router::new()
        .route("/auth/info", get(auth::auth_info))
        .route("/auth/login", get(auth::login))
        .route("/auth/callback", get(auth::callback))
        .route("/auth/logout", post(auth::logout))
        .with_state(state.clone());

    // Everything here requires an Identity; the extractor rejects without one.
    let api = Router::new()
        .route("/me", get(auth::me))
        .route("/tokens", get(auth::list_tokens).post(auth::create_token))
        .route("/tokens/:id", delete(auth::revoke_token))
        .route("/admin/users", get(auth::list_users))
        .route("/admin/users/:id", delete(auth::delete_user))
        .route("/admin/claim-unowned", post(auth::claim_unowned))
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

    // Media sits outside /api so a <video> tag gets a clean URL; the session
    // cookie travels with it automatically, so no credential in the query.
    let media = Router::new()
        .route("/*path", get(files::serve).delete(files::delete_file))
        .with_state(state.clone());

    Router::new()
        .merge(public)
        .nest("/api", api)
        .nest("/media", media)
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_identity,
        ))
}

async fn stats(State(state): State<AppState>, id: Identity) -> Result<impl IntoResponse, AppError> {
    // Counts follow the same visibility rule as the lists they summarise, so
    // the badge in the UI matches what the queue actually shows.
    let scope = id.scope().map(str::to_owned);
    let count = |status: &'static str| {
        let pool = state.pool.clone();
        let scope = scope.clone();
        async move {
            match scope {
                Some(uid) => sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM downloads WHERE status = ?1 AND user_id = ?2",
                )
                .bind(status)
                .bind(uid)
                .fetch_one(&pool)
                .await
                .unwrap_or(0),
                None => {
                    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM downloads WHERE status = ?1")
                        .bind(status)
                        .fetch_one(&pool)
                        .await
                        .unwrap_or(0)
                }
            }
        }
    };

    let (queued, running, done, error) = tokio::join!(
        count("queued"),
        count("running"),
        count("done"),
        count("error")
    );
    // Must follow the same visibility rule as the subscription list, or the
    // count in the UI contradicts what the list shows.
    let subscriptions = match id.scope() {
        Some(uid) => {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM subscriptions WHERE user_id = ?1")
                .bind(uid)
                .fetch_one(&state.pool)
                .await
                .unwrap_or(0)
        }
        None => sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM subscriptions")
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0),
    };

    Ok(Json(crate::models::Stats {
        queued,
        running,
        done,
        error,
        subscriptions,
        ytdlp_version: state.ytdlp.version().await,
    }))
}

async fn update_ytdlp(
    State(state): State<AppState>,
    crate::auth::Admin(_): crate::auth::Admin,
) -> Result<impl IntoResponse, AppError> {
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
    _id: Identity,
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
