use crate::error::{AppError, AppResult};
use crate::models::{NewSubscription, Subscription, UpdateSubscription};
use crate::state::{AppState, Event};
use crate::worker::sanitize_component;
use axum::{
    extract::{Path, State},
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

pub async fn list(State(state): State<AppState>) -> AppResult<impl IntoResponse> {
    let rows: Vec<Subscription> =
        sqlx::query_as("SELECT * FROM subscriptions ORDER BY name COLLATE NOCASE ASC")
            .fetch_all(&state.pool)
            .await?;
    Ok(Json(rows))
}

pub async fn create(
    State(state): State<AppState>,
    Json(req): Json<NewSubscription>,
) -> AppResult<impl IntoResponse> {
    let url = crate::api::downloads::validate_url(&req.url)?;

    let existing: Option<(String,)> = sqlx::query_as("SELECT id FROM subscriptions WHERE url = ?1")
        .bind(&url)
        .fetch_optional(&state.pool)
        .await?;
    if existing.is_some() {
        return Err(AppError::BadRequest(
            "already subscribed to that URL".into(),
        ));
    }

    // Derive a display name from the channel itself unless one was supplied,
    // so the common case is a single paste with no extra typing.
    let name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(n) => n.to_string(),
        None => match state.ytdlp.list_playlist(&url, 1).await {
            Ok(info) => info
                .title
                .clone()
                .or_else(|| info.best_uploader())
                .unwrap_or_else(|| url.clone()),
            Err(e) => {
                return Err(AppError::BadRequest(format!(
                    "could not read that channel: {e}"
                )))
            }
        },
    };

    let id = Uuid::new_v4().to_string();
    let folder = req
        .folder
        .as_deref()
        .map(sanitize_component)
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| sanitize_component(&name));

    sqlx::query(
        "INSERT INTO subscriptions (id, url, name, kind, quality, audio_format, enabled, \
         interval_mins, fetch_limit, backfill, folder, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10, ?11)",
    )
    .bind(&id)
    .bind(&url)
    .bind(&name)
    .bind(req.kind.as_str())
    .bind(req.quality.clone())
    .bind(req.audio_format.clone())
    .bind(req.interval_mins.unwrap_or(60).clamp(5, 60 * 24 * 7))
    .bind(req.fetch_limit.unwrap_or(10).clamp(0, 5000))
    .bind(if req.backfill { 1 } else { 0 })
    .bind(&folder)
    .bind(Utc::now().to_rfc3339())
    .execute(&state.pool)
    .await?;

    let sub: Subscription = sqlx::query_as("SELECT * FROM subscriptions WHERE id = ?1")
        .bind(&id)
        .fetch_one(&state.pool)
        .await?;

    state.emit(Event::Changed);

    // Poll immediately so the user sees something happen right away.
    let st = state.clone();
    let s = sub.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::scheduler::poll_subscription(&st, &s).await {
            tracing::warn!(sub = %s.name, error = %e, "initial poll failed");
            let _ = sqlx::query(
                "UPDATE subscriptions SET last_polled = ?1, last_error = ?2 WHERE id = ?3",
            )
            .bind(Utc::now().to_rfc3339())
            .bind(e.to_string())
            .bind(&s.id)
            .execute(&st.pool)
            .await;
            st.emit(Event::Changed);
        }
    });

    Ok(Json(sub))
}

pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateSubscription>,
) -> AppResult<impl IntoResponse> {
    let mut sub: Subscription = sqlx::query_as("SELECT * FROM subscriptions WHERE id = ?1")
        .bind(&id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or(AppError::NotFound)?;

    if let Some(n) = req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sub.name = n.to_string();
    }
    if let Some(k) = req.kind {
        sub.kind = k.as_str().to_string();
    }
    if req.quality.is_some() {
        sub.quality = req.quality.clone().filter(|s| !s.is_empty());
    }
    if req.audio_format.is_some() {
        sub.audio_format = req.audio_format.clone().filter(|s| !s.is_empty());
    }
    if let Some(e) = req.enabled {
        sub.enabled = if e { 1 } else { 0 };
    }
    if let Some(i) = req.interval_mins {
        sub.interval_mins = i.clamp(5, 60 * 24 * 7);
    }
    if let Some(f) = req.fetch_limit {
        sub.fetch_limit = f.clamp(0, 5000);
    }
    if let Some(f) = req.folder.as_deref() {
        let clean = sanitize_component(f);
        sub.folder = if clean.is_empty() { None } else { Some(clean) };
    }

    sqlx::query(
        "UPDATE subscriptions SET name = ?1, kind = ?2, quality = ?3, audio_format = ?4, \
         enabled = ?5, interval_mins = ?6, fetch_limit = ?7, folder = ?8 WHERE id = ?9",
    )
    .bind(&sub.name)
    .bind(&sub.kind)
    .bind(&sub.quality)
    .bind(&sub.audio_format)
    .bind(sub.enabled)
    .bind(sub.interval_mins)
    .bind(sub.fetch_limit)
    .bind(&sub.folder)
    .bind(&id)
    .execute(&state.pool)
    .await?;

    state.emit(Event::Changed);
    Ok(Json(sub))
}

pub async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let res = sqlx::query("DELETE FROM subscriptions WHERE id = ?1")
        .bind(&id)
        .execute(&state.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    state.emit(Event::Changed);
    Ok(Json(json!({ "ok": true })))
}

pub async fn poll_now(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let sub: Subscription = sqlx::query_as("SELECT * FROM subscriptions WHERE id = ?1")
        .bind(&id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or(AppError::NotFound)?;

    let added = crate::scheduler::poll_subscription(&state, &sub)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    Ok(Json(json!({ "added": added })))
}
