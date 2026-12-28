use crate::auth::Identity;
use crate::error::{AppError, AppResult};
use crate::models::LibraryFile;
use crate::state::{AppState, Event};
use axum::{
    extract::{Path as AxPath, Query, State},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::path::{Component, Path, PathBuf};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use walkdir::WalkDir;

const MEDIA_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "flv", "m4v", "ts", "mp3", "m4a", "opus", "ogg", "flac",
    "wav", "aac",
];

#[derive(Debug, Deserialize)]
pub struct LibraryQuery {
    /// "video", "audio", or omitted for both.
    pub kind: Option<String>,
    pub limit: Option<usize>,
    pub search: Option<String>,
}

/// List the media the caller may see.
///
/// With a shared media tree, privacy cannot come from the directory layout,
/// so for a regular user the listing is driven by their own download rows and
/// never by walking the disk. Admins get the disk walk, which also surfaces
/// files with no owning row — anything pre-existing, or inherited from the
/// single-user era.
pub async fn library(
    State(state): State<AppState>,
    id: Identity,
    Query(q): Query<LibraryQuery>,
) -> AppResult<impl IntoResponse> {
    let limit = q.limit.unwrap_or(500).clamp(1, 5000);
    let search = q.search.as_deref().map(str::to_lowercase);

    if let Some(uid) = id.scope() {
        return Ok(Json(
            own_library(&state, uid, q.kind.as_deref(), search.as_deref(), limit).await?,
        ));
    }
    Ok(Json(
        full_library(&state, q.kind.clone(), search, limit).await?,
    ))
}

/// A regular user's view: their finished downloads that are still on disk.
async fn own_library(
    state: &AppState,
    user_id: &str,
    kind: Option<&str>,
    search: Option<&str>,
    limit: usize,
) -> AppResult<Vec<LibraryFile>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT filepath, kind FROM downloads \
         WHERE user_id = ?1 AND filepath IS NOT NULL AND status = 'done' \
         ORDER BY finished_at DESC",
    )
    .bind(user_id)
    .fetch_all(&state.pool)
    .await?;

    let root = state.cfg.download_dir.clone();
    let kind = kind.map(str::to_owned);
    let search = search.map(str::to_owned);

    // Statting a few hundred files is blocking work.
    let files = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        for (rel, row_kind) in rows {
            if let Some(k) = &kind {
                if &row_kind != k {
                    continue;
                }
            }
            let abs = root.join(&rel);
            let name = abs
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| rel.clone());
            if let Some(s) = &search {
                if !name.to_lowercase().contains(s) {
                    continue;
                }
            }
            // A row can outlive its file, if it was deleted outside ytdlr.
            let Ok(md) = std::fs::metadata(&abs) else {
                continue;
            };
            out.push(LibraryFile {
                path: rel,
                name,
                size: md.len(),
                modified: md
                    .modified()
                    .ok()
                    .map(|t| DateTime::<Utc>::from(t).to_rfc3339()),
                kind: row_kind,
                owner: None,
            });
            if out.len() >= limit {
                break;
            }
        }
        out
    })
    .await
    .map_err(|e| AppError::Other(anyhow::anyhow!(e)))?;

    Ok(files)
}

/// The admin view: everything on disk, annotated with an owner where one is known.
async fn full_library(
    state: &AppState,
    kind_filter: Option<String>,
    search: Option<String>,
    limit: usize,
) -> AppResult<Vec<LibraryFile>> {
    // filepath -> username, for annotation.
    let owners: std::collections::HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT d.filepath, u.username FROM downloads d \
         JOIN users u ON u.id = d.user_id WHERE d.filepath IS NOT NULL",
    )
    .fetch_all(&state.pool)
    .await?
    .into_iter()
    .collect();

    let root = state.cfg.download_dir.clone();
    let video_sub = state.cfg.video_subdir.clone();
    let audio_sub = state.cfg.audio_subdir.clone();

    let files = tokio::task::spawn_blocking(move || {
        let mut out: Vec<LibraryFile> = Vec::new();

        let mut roots: Vec<(PathBuf, &'static str)> = Vec::new();
        match kind_filter.as_deref() {
            Some("video") => roots.push((root.join(&video_sub), "video")),
            Some("audio") => roots.push((root.join(&audio_sub), "audio")),
            _ => {
                roots.push((root.join(&video_sub), "video"));
                roots.push((root.join(&audio_sub), "audio"));
            }
        }

        for (dir, kind) in roots {
            if !dir.exists() {
                continue;
            }
            for entry in WalkDir::new(&dir)
                .max_depth(6)
                .follow_links(false)
                .into_iter()
                .filter_map(Result::ok)
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_lowercase())
                    .unwrap_or_default();
                if !MEDIA_EXTS.contains(&ext.as_str()) {
                    continue;
                }

                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if let Some(s) = &search {
                    if !name.to_lowercase().contains(s) {
                        continue;
                    }
                }

                let Ok(md) = entry.metadata() else { continue };
                let rel = path
                    .strip_prefix(&root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .to_string();

                out.push(LibraryFile {
                    owner: owners.get(&rel).cloned(),
                    path: rel,
                    name,
                    size: md.len(),
                    modified: md
                        .modified()
                        .ok()
                        .map(|t| DateTime::<Utc>::from(t).to_rfc3339()),
                    kind: kind.to_string(),
                });
            }
        }

        out.sort_by(|a, b| b.modified.cmp(&a.modified));
        out.truncate(limit);
        out
    })
    .await
    .map_err(|e| AppError::Other(anyhow::anyhow!(e)))?;

    Ok(files)
}

/// May this caller read this file? Ownership is proven by having a download
/// row that points at it; admins may read anything under the media root.
async fn may_read(state: &AppState, id: &Identity, rel: &str) -> AppResult<bool> {
    let Some(uid) = id.scope() else {
        return Ok(true);
    };
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM downloads WHERE filepath = ?1 AND user_id = ?2")
            .bind(rel)
            .bind(uid)
            .fetch_one(&state.pool)
            .await?;
    Ok(n > 0)
}

/// Stream a media file. Delegates to `ServeFile` so HTTP range requests work,
/// which is what lets a browser seek in a large video.
pub async fn serve(
    State(state): State<AppState>,
    id: Identity,
    AxPath(path): AxPath<String>,
    req: Request<axum::body::Body>,
) -> Response {
    let abs = match resolve_media_path(&state.cfg.download_dir, &path) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    // NotFound rather than Forbidden: a user who cannot see a file should not
    // learn that it exists.
    match may_read(&state, &id, &path).await {
        Ok(true) => {}
        Ok(false) => return AppError::NotFound.into_response(),
        Err(e) => return e.into_response(),
    }

    if !abs.is_file() {
        return AppError::NotFound.into_response();
    }

    let mime = mime_guess::from_path(&abs).first_or_octet_stream();
    let service = ServeFile::new_with_mime(&abs, &mime);

    match service.oneshot(req).await {
        Ok(res) => res.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "serving file failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub async fn delete_file(
    State(state): State<AppState>,
    id: Identity,
    AxPath(path): AxPath<String>,
) -> AppResult<impl IntoResponse> {
    let abs = resolve_media_path(&state.cfg.download_dir, &path)?;

    if !may_read(&state, &id, &path).await? {
        return Err(AppError::NotFound);
    }
    if !abs.is_file() {
        return Err(AppError::NotFound);
    }

    // The tree is shared, so refuse rather than destroy something another
    // person still has in their library.
    if let Some(uid) = id.scope() {
        let others: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM downloads WHERE filepath = ?1 \
             AND (user_id IS NULL OR user_id <> ?2)",
        )
        .bind(&path)
        .bind(uid)
        .fetch_one(&state.pool)
        .await?;

        if others > 0 {
            return Err(AppError::Conflict(
                "another user also has this file in their library, so it was not deleted".into(),
            ));
        }
    }

    tokio::fs::remove_file(&abs).await?;

    // Keep the history rows but drop the now-dangling file reference.
    sqlx::query("UPDATE downloads SET filepath = NULL WHERE filepath = ?1")
        .bind(&path)
        .execute(&state.pool)
        .await?;

    state.emit(Event::Changed);
    Ok(Json(json!({ "ok": true })))
}

/// Map a client-supplied relative path to an absolute one inside the download
/// root, refusing anything that tries to climb out of it.
pub fn resolve_media_path(root: &Path, rel: &str) -> Result<PathBuf, AppError> {
    let decoded = urlencoding::decode(rel)
        .map_err(|_| AppError::BadRequest("bad path encoding".into()))?
        .into_owned();

    let candidate = Path::new(&decoded);
    if candidate.is_absolute() {
        return Err(AppError::BadRequest("path must be relative".into()));
    }

    // Reject traversal before touching the filesystem, so a missing file
    // cannot be used to probe paths outside the root.
    for comp in candidate.components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir => {}
            _ => return Err(AppError::BadRequest("invalid path".into())),
        }
    }

    let joined = root.join(candidate);

    // Second line of defence: resolve symlinks and re-check containment.
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    match joined.canonicalize() {
        Ok(real) => {
            if !real.starts_with(&canon_root) {
                return Err(AppError::BadRequest("invalid path".into()));
            }
            Ok(real)
        }
        // The file may legitimately not exist yet; callers check is_file().
        Err(_) => Ok(joined),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/tmp/ytdlr-test-root";

    #[test]
    fn rejects_traversal_and_absolute() {
        let root = Path::new(ROOT);
        assert!(resolve_media_path(root, "../../etc/passwd").is_err());
        assert!(resolve_media_path(root, "video/../../etc/passwd").is_err());
        assert!(resolve_media_path(root, "/etc/passwd").is_err());
        // Percent-encoded traversal is decoded before the component check.
        assert!(resolve_media_path(root, "..%2F..%2Fetc%2Fpasswd").is_err());
        assert!(resolve_media_path(root, "video/%2e%2e/%2e%2e/etc/passwd").is_err());
    }

    #[test]
    fn accepts_paths_inside_root() {
        let root = Path::new(ROOT);
        let p = resolve_media_path(root, "video/Some%20Clip.mp4").unwrap();
        assert_eq!(p, PathBuf::from(format!("{ROOT}/video/Some Clip.mp4")));

        let p = resolve_media_path(root, "audio/sub/track.mp3").unwrap();
        assert!(p.ends_with("audio/sub/track.mp3"));
        assert!(p.starts_with(ROOT));
    }

    #[test]
    fn a_resolved_path_never_escapes_the_root() {
        let root = Path::new(ROOT);
        for probe in ["video/x.mp4", "./video/x.mp4", "a/b/c/d/e.mp3"] {
            let p = resolve_media_path(root, probe).unwrap();
            assert!(p.starts_with(ROOT), "{probe} escaped the root as {p:?}");
        }
    }
}
