use crate::error::{AppError, AppResult};
use crate::models::{Download, NewDownload};
use crate::state::{AppState, Event};
use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub subscription_id: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> AppResult<impl IntoResponse> {
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);

    let rows: Vec<Download> = match (q.status.as_deref(), q.subscription_id.as_deref()) {
        (Some(s), None) => {
            sqlx::query_as(
                "SELECT * FROM downloads WHERE status = ?1 ORDER BY created_at DESC LIMIT ?2",
            )
            .bind(s)
            .bind(limit)
            .fetch_all(&state.pool)
            .await?
        }
        (None, Some(sid)) => {
            sqlx::query_as(
                "SELECT * FROM downloads WHERE subscription_id = ?1 \
             ORDER BY created_at DESC LIMIT ?2",
            )
            .bind(sid)
            .bind(limit)
            .fetch_all(&state.pool)
            .await?
        }
        (Some(s), Some(sid)) => {
            sqlx::query_as(
                "SELECT * FROM downloads WHERE status = ?1 AND subscription_id = ?2 \
             ORDER BY created_at DESC LIMIT ?3",
            )
            .bind(s)
            .bind(sid)
            .bind(limit)
            .fetch_all(&state.pool)
            .await?
        }
        (None, None) => {
            sqlx::query_as("SELECT * FROM downloads ORDER BY created_at DESC LIMIT ?1")
                .bind(limit)
                .fetch_all(&state.pool)
                .await?
        }
    };

    Ok(Json(rows))
}

#[derive(Debug, Deserialize)]
pub struct ProbeQuery {
    pub url: String,
}

/// Metadata preview so the UI can show what it is about to fetch.
pub async fn probe(
    State(state): State<AppState>,
    Query(q): Query<ProbeQuery>,
) -> AppResult<impl IntoResponse> {
    let url = validate_url(&q.url)?;
    let info = state
        .ytdlp
        .probe(&url)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Json(json!({
        "id": info.id,
        "title": info.title,
        "uploader": info.best_uploader(),
        "extractor": info.best_extractor(),
        "thumbnail": info.thumbnail,
        "duration": info.duration_secs(),
        "is_playlist": info.is_playlist(),
    })))
}

pub async fn create(
    State(state): State<AppState>,
    Json(req): Json<NewDownload>,
) -> AppResult<impl IntoResponse> {
    let url = validate_url(&req.url)?;
    let now = Utc::now().to_rfc3339();
    let kind = req.kind;

    // A playlist or channel URL fans out into one job per entry, so each item
    // gets its own progress, retry and error state.
    if req.playlist {
        let limit = req.playlist_limit.clamp(0, 5000);
        let info = state
            .ytdlp
            .list_playlist(&url, limit)
            .await
            .map_err(|e| AppError::BadRequest(e.to_string()))?;
        let entries = info.entries.unwrap_or_default();
        if entries.is_empty() {
            return Err(AppError::BadRequest(
                "no playlist entries found at that URL".into(),
            ));
        }

        let mut ids = Vec::new();
        for entry in entries {
            if entry.is_upcoming() {
                continue;
            }
            let Some(eurl) = entry.resolved_url() else {
                continue;
            };
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO downloads (id, url, kind, status, title, thumbnail, duration, \
                 quality, audio_format, video_id, created_at) \
                 VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )
            .bind(&id)
            .bind(&eurl)
            .bind(kind.as_str())
            .bind(entry.title.clone())
            .bind(entry.thumbnail.clone())
            .bind(entry.duration.map(|d| d.round() as i64))
            .bind(req.quality.clone())
            .bind(req.audio_format.clone())
            .bind(entry.id.clone())
            .bind(&now)
            .execute(&state.pool)
            .await?;
            ids.push(id);
        }

        state.emit(Event::Changed);
        state.notify_work();
        return Ok(Json(json!({ "queued": ids.len(), "ids": ids })));
    }

    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO downloads (id, url, kind, status, quality, audio_format, created_at) \
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
    )
    .bind(&id)
    .bind(&url)
    .bind(kind.as_str())
    .bind(req.quality.clone())
    .bind(req.audio_format.clone())
    .bind(&now)
    .execute(&state.pool)
    .await?;

    state.emit(Event::Changed);
    state.notify_work();
    Ok(Json(json!({ "queued": 1, "ids": [id] })))
}

pub async fn retry(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let res = sqlx::query(
        "UPDATE downloads SET status = 'queued', progress = 0.0, error = NULL, \
         started_at = NULL, finished_at = NULL, speed = NULL, eta = NULL \
         WHERE id = ?1 AND status IN ('error', 'cancelled', 'done')",
    )
    .bind(&id)
    .execute(&state.pool)
    .await?;

    if res.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    state.emit(Event::Changed);
    state.notify_work();
    Ok(Json(json!({ "ok": true })))
}

pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    // Running: fire the cancellation channel, which kills the child process.
    if let Some(tx) = state.running.lock().await.remove(&id) {
        let _ = tx.send(());
        return Ok(Json(json!({ "ok": true, "was": "running" })));
    }

    // Still queued: just take it out of the queue.
    let res = sqlx::query(
        "UPDATE downloads SET status = 'cancelled', finished_at = ?1 \
         WHERE id = ?2 AND status = 'queued'",
    )
    .bind(Utc::now().to_rfc3339())
    .bind(&id)
    .execute(&state.pool)
    .await?;

    if res.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    state.emit(Event::Changed);
    Ok(Json(json!({ "ok": true, "was": "queued" })))
}

#[derive(Debug, Deserialize)]
pub struct RemoveQuery {
    /// Also unlink the media file from disk.
    #[serde(default)]
    pub delete_file: bool,
}

pub async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<RemoveQuery>,
) -> AppResult<impl IntoResponse> {
    if let Some(tx) = state.running.lock().await.remove(&id) {
        let _ = tx.send(());
    }

    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT filepath FROM downloads WHERE id = ?1")
            .bind(&id)
            .fetch_optional(&state.pool)
            .await?;
    let Some((filepath,)) = row else {
        return Err(AppError::NotFound);
    };

    if q.delete_file {
        if let Some(rel) = filepath {
            match crate::api::files::resolve_media_path(&state.cfg.download_dir, &rel) {
                Ok(abs) => {
                    if let Err(e) = tokio::fs::remove_file(&abs).await {
                        tracing::warn!(path = %abs.display(), error = %e, "removing file failed");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "refusing to delete outside media root"),
            }
        }
    }

    sqlx::query("DELETE FROM downloads WHERE id = ?1")
        .bind(&id)
        .execute(&state.pool)
        .await?;

    state.emit(Event::Changed);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct ClearQuery {
    /// Which statuses to purge from history. Files are left on disk.
    pub status: Option<String>,
}

pub async fn clear(
    State(state): State<AppState>,
    Query(q): Query<ClearQuery>,
) -> AppResult<impl IntoResponse> {
    let status = q.status.unwrap_or_else(|| "done,error,cancelled".into());
    let wanted: Vec<&str> = status
        .split(',')
        .map(str::trim)
        .filter(|s| matches!(*s, "done" | "error" | "cancelled" | "queued"))
        .collect();

    if wanted.is_empty() {
        return Err(AppError::BadRequest("no valid statuses given".into()));
    }

    let mut removed = 0u64;
    for s in wanted {
        removed += sqlx::query("DELETE FROM downloads WHERE status = ?1")
            .bind(s)
            .execute(&state.pool)
            .await?
            .rows_affected();
    }

    state.emit(Event::Changed);
    Ok(Json(json!({ "removed": removed })))
}

/// Reject anything that is not plainly an http(s) URL. yt-dlp would happily
/// accept a local path or a `file://` URL otherwise.
pub fn validate_url(raw: &str) -> Result<String, AppError> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(AppError::BadRequest("url is required".into()));
    }
    if url.len() > 2048 {
        return Err(AppError::BadRequest("url is too long".into()));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(AppError::BadRequest(
            "url must start with http:// or https://".into(),
        ));
    }
    // A leading '-' would be read as a flag; the http check above already
    // prevents it, but keep the intent explicit.
    if url.starts_with('-') {
        return Err(AppError::BadRequest("invalid url".into()));
    }
    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation() {
        assert!(validate_url("https://youtu.be/abc").is_ok());
        assert!(validate_url("http://example.com/v").is_ok());
        assert!(validate_url("  https://x.test/a  ").unwrap() == "https://x.test/a");

        assert!(validate_url("").is_err());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("/etc/passwd").is_err());
        assert!(validate_url("--version").is_err());
        assert!(validate_url("ftp://example.com/a").is_err());
    }
}
