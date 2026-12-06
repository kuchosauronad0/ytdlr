//! Download queue dispatcher.
//!
//! A single dispatcher task claims queued rows from SQLite and spawns one task
//! per download, bounded by `cfg.concurrency`. Claiming happens in a single
//! UPDATE..RETURNING statement so a restart or a second dispatcher can never
//! hand the same job to two workers.

use crate::models::Kind;
use crate::state::{AppState, Event};
use crate::ytdlp::Progress;
use chrono::Utc;
use sqlx::Row;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Semaphore};

pub fn spawn(state: AppState) {
    tokio::spawn(async move { dispatcher(state).await });
}

async fn dispatcher(state: AppState) {
    let permits = Arc::new(Semaphore::new(state.cfg.concurrency.max(1)));
    tracing::info!(
        concurrency = state.cfg.concurrency.max(1),
        "download worker started"
    );

    loop {
        // Held for the lifetime of the spawned job, so at most `concurrency`
        // downloads run at once.
        let permit = match permits.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => return, // semaphore closed: shutting down
        };

        let job = match claim_next(&state).await {
            Ok(Some(j)) => j,
            Ok(None) => {
                drop(permit);
                // Nothing to do. Wake on new work, but also poll occasionally
                // so a row inserted by another process is not missed forever.
                tokio::select! {
                    _ = state.wake.notified() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
                }
                continue;
            }
            Err(e) => {
                tracing::error!(error = %e, "claiming job failed");
                drop(permit);
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
        };

        // Register cancellation before spawning, so a cancel that arrives in
        // the same instant as the spawn cannot miss the job.
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        state.running.lock().await.insert(job.id.clone(), cancel_tx);

        let st = state.clone();
        let id = job.id.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = run_job(st.clone(), job) => {}
                _ = cancel_rx => {
                    // Dropping the download future kills the child process.
                    mark_cancelled(&st, &id).await;
                    tracing::info!(id = %id, "download cancelled");
                }
            }
            drop(permit);
            st.running.lock().await.remove(&id);
            st.emit(Event::Changed);
            st.notify_work();
        });
    }
}

async fn mark_cancelled(state: &AppState, id: &str) {
    let now = Utc::now().to_rfc3339();
    let _ = sqlx::query(
        "UPDATE downloads SET status = 'cancelled', finished_at = ?1, speed = NULL, \
         eta = NULL WHERE id = ?2 AND status = 'running'",
    )
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
}

#[derive(Debug, Clone)]
pub struct ClaimedJob {
    pub id: String,
    pub url: String,
    pub kind: String,
    pub quality: Option<String>,
    pub audio_format: Option<String>,
    /// Resolved from the owning subscription, when there is one.
    pub folder: Option<String>,
}

/// Atomically move one queued row to 'running' and return it.
async fn claim_next(state: &AppState) -> anyhow::Result<Option<ClaimedJob>> {
    let now = Utc::now().to_rfc3339();
    let row = sqlx::query(
        "UPDATE downloads SET status = 'running', started_at = ?1 \
         WHERE id = ( \
             SELECT id FROM downloads WHERE status = 'queued' \
             ORDER BY created_at ASC LIMIT 1 \
         ) \
         RETURNING id, url, kind, quality, audio_format, subscription_id",
    )
    .bind(&now)
    .fetch_optional(&state.pool)
    .await?;

    let Some(row) = row else { return Ok(None) };

    let subscription_id: Option<String> = row.try_get("subscription_id")?;
    let folder = match &subscription_id {
        Some(sid) => sqlx::query("SELECT folder FROM subscriptions WHERE id = ?1")
            .bind(sid)
            .fetch_optional(&state.pool)
            .await?
            .and_then(|r| r.try_get::<Option<String>, _>("folder").ok().flatten()),
        None => None,
    };

    Ok(Some(ClaimedJob {
        id: row.try_get("id")?,
        url: row.try_get("url")?,
        kind: row.try_get("kind")?,
        quality: row.try_get("quality")?,
        audio_format: row.try_get("audio_format")?,
        folder,
    }))
}

async fn run_job(state: AppState, job: ClaimedJob) {
    let kind = Kind::parse(&job.kind);
    state.emit(Event::Changed);
    tracing::info!(id = %job.id, url = %job.url, kind = ?kind, "download started");

    // Fill in metadata first so the UI has a title and thumbnail while the
    // bytes are still moving. A probe failure is not fatal on its own; the
    // download attempt below produces the authoritative error.
    match state.ytdlp.probe(&job.url).await {
        Ok(info) => {
            let _ = sqlx::query(
                "UPDATE downloads SET title = ?1, uploader = ?2, extractor = ?3, \
                 thumbnail = ?4, duration = ?5, video_id = COALESCE(video_id, ?6) WHERE id = ?7",
            )
            .bind(info.title.clone())
            .bind(info.best_uploader())
            .bind(info.best_extractor())
            .bind(info.thumbnail.clone())
            .bind(info.duration_secs())
            .bind(info.id.clone())
            .bind(&job.id)
            .execute(&state.pool)
            .await;
            state.emit(Event::Changed);
        }
        Err(e) => tracing::warn!(id = %job.id, error = %e, "metadata probe failed"),
    }

    let dest = destination_dir(&state, kind, job.folder.as_deref());

    let (tx, mut rx) = mpsc::channel::<Progress>(32);

    // Progress writer: coalesces updates so a fast download does not issue
    // hundreds of writes per second.
    let prog_state = state.clone();
    let prog_id = job.id.clone();
    let progress_task = tokio::spawn(async move {
        let mut last_write = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let mut latest: Option<Progress> = None;
        loop {
            let got = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await;
            match got {
                Ok(Some(p)) => latest = Some(p),
                Ok(None) => break,
                Err(_) => {}
            }
            if let Some(p) = latest.clone() {
                if last_write.elapsed() >= std::time::Duration::from_millis(700) {
                    last_write = std::time::Instant::now();
                    let _ = sqlx::query(
                        "UPDATE downloads SET progress = ?1, speed = ?2, eta = ?3 WHERE id = ?4",
                    )
                    .bind(p.percent)
                    .bind(p.speed.clone())
                    .bind(p.eta.clone())
                    .bind(&prog_id)
                    .execute(&prog_state.pool)
                    .await;
                    prog_state.emit(Event::Progress {
                        id: prog_id.clone(),
                        progress: p.percent,
                        speed: p.speed,
                        eta: p.eta,
                    });
                }
            }
        }
    });

    let result = state
        .ytdlp
        .download(
            &job.url,
            kind,
            job.quality.as_deref(),
            job.audio_format.as_deref(),
            &dest,
            tx,
        )
        .await;

    progress_task.abort();
    let now = Utc::now().to_rfc3339();

    match result {
        Ok(outcome) => {
            let rel = outcome
                .filepath
                .as_ref()
                .map(|p| relativize(&state.cfg.download_dir, p));
            let _ = sqlx::query(
                "UPDATE downloads SET status = 'done', progress = 100.0, filepath = ?1, \
                 filesize = ?2, finished_at = ?3, speed = NULL, eta = NULL, error = NULL \
                 WHERE id = ?4",
            )
            .bind(rel.clone())
            .bind(outcome.filesize.map(|s| s as i64))
            .bind(&now)
            .bind(&job.id)
            .execute(&state.pool)
            .await;
            tracing::info!(id = %job.id, file = ?rel, "download finished");
        }
        Err(e) => {
            let msg = e.to_string();
            let _ = sqlx::query(
                "UPDATE downloads SET status = 'error', error = ?1, finished_at = ?2, \
                 speed = NULL, eta = NULL WHERE id = ?3",
            )
            .bind(&msg)
            .bind(&now)
            .bind(&job.id)
            .execute(&state.pool)
            .await;
            tracing::warn!(id = %job.id, error = %msg, "download failed");
        }
    }
}

/// Media lands under `<root>/<video|audio>/<optional subscription folder>`.
pub fn destination_dir(state: &AppState, kind: Kind, folder: Option<&str>) -> PathBuf {
    let base = match kind {
        Kind::Video => state.cfg.video_dir(),
        Kind::Audio => state.cfg.audio_dir(),
    };
    match folder.map(sanitize_component).filter(|f| !f.is_empty()) {
        Some(f) => base.join(f),
        None => base,
    }
}

/// Keep user-supplied folder names from escaping the download root.
pub fn sanitize_component(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect::<String>()
        .trim()
        .trim_matches('.')
        .to_string()
}

/// Store paths relative to the download root so the volume can move.
fn relativize(root: &std::path::Path, p: &std::path::Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_blocks_traversal() {
        assert_eq!(sanitize_component("../../etc"), "_.._etc");
        assert_eq!(sanitize_component("Some Channel"), "Some Channel");
        assert_eq!(sanitize_component("a/b"), "a_b");
        assert_eq!(sanitize_component("..."), "");
    }

    #[test]
    fn relativize_strips_root() {
        let root = std::path::Path::new("/data/downloads");
        let p = std::path::Path::new("/data/downloads/video/clip.mp4");
        assert_eq!(relativize(root, p), "video/clip.mp4");
        // A path outside the root is kept verbatim rather than mangled.
        let outside = std::path::Path::new("/tmp/clip.mp4");
        assert_eq!(relativize(root, outside), "/tmp/clip.mp4");
    }
}
