use anyhow::{bail, Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::path::Path;
use std::str::FromStr;

fn journal_mode(name: &str) -> Result<SqliteJournalMode> {
    Ok(match name.trim().to_ascii_lowercase().as_str() {
        "wal" => SqliteJournalMode::Wal,
        "delete" => SqliteJournalMode::Delete,
        "truncate" => SqliteJournalMode::Truncate,
        "persist" => SqliteJournalMode::Persist,
        "memory" => SqliteJournalMode::Memory,
        "off" => SqliteJournalMode::Off,
        other => bail!(
            "unknown sqlite_journal_mode {other:?}; expected wal, delete, truncate, \
             persist, memory or off"
        ),
    })
}

pub async fn connect(path: &Path, requested_mode: &str) -> Result<SqlitePool> {
    if let Some(parent) = path.parent() {
        crate::paths::prepare_dir(parent).await?;
    }

    let mode = journal_mode(requested_mode)?;

    let pool = match open(path, mode).await {
        Ok(pool) => pool,
        Err(e) if mode == SqliteJournalMode::Wal => {
            // WAL needs shared memory. FUSE-backed storage (Unraid's
            // /mnt/user, most network mounts) often cannot provide it, and
            // the failure is opaque. Degrade rather than refuse to start.
            tracing::warn!(
                error = %e,
                "opening the database in WAL mode failed; retrying with journal_mode=DELETE. \
                 This is expected on FUSE or network storage. To silence this, set \
                 YTDLR_SQLITE_JOURNAL_MODE=delete, or move the database to local storage."
            );
            open(path, SqliteJournalMode::Delete)
                .await
                .with_context(|| format!("opening database {}", path.display()))?
        }
        Err(e) => {
            return Err(e).with_context(|| format!("opening database {}", path.display()));
        }
    };

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .context("running migrations")?;

    // Anything left 'running' from a previous process is orphaned: the
    // child yt-dlp process died with us. Put it back in the queue.
    let requeued = sqlx::query(
        "UPDATE downloads SET status = 'queued', progress = 0.0, speed = NULL, eta = NULL, \
         started_at = NULL WHERE status = 'running'",
    )
    .execute(&pool)
    .await?
    .rows_affected();

    if requeued > 0 {
        tracing::info!(count = requeued, "requeued interrupted downloads");
    }

    Ok(pool)
}

async fn open(path: &Path, mode: SqliteJournalMode) -> Result<SqlitePool> {
    let url = format!("sqlite://{}", path.display());
    let opts = SqliteConnectOptions::from_str(&url)?
        .create_if_missing(true)
        .busy_timeout(std::time::Duration::from_secs(15))
        .foreign_keys(true)
        .journal_mode(mode)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal);

    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await?;

    // connect_with is lazy about surfacing some errors; force a round trip so
    // a broken journal mode fails here, where it can be handled.
    sqlx::query("SELECT 1").execute(&pool).await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_modes_parse_case_insensitively() {
        assert_eq!(journal_mode("wal").unwrap(), SqliteJournalMode::Wal);
        assert_eq!(journal_mode("WAL").unwrap(), SqliteJournalMode::Wal);
        assert_eq!(journal_mode(" delete ").unwrap(), SqliteJournalMode::Delete);
        assert!(journal_mode("nonsense").is_err());
    }

    #[tokio::test]
    async fn opens_and_migrates_in_both_journal_modes() {
        for mode in ["wal", "delete"] {
            let dir = std::env::temp_dir().join(format!("ytdlr-db-{mode}"));
            let _ = tokio::fs::remove_dir_all(&dir).await;
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let db = dir.join("ytdlr.sqlite");

            let pool = connect(&db, mode).await.expect("should open");
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM downloads")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(n, 0);
            pool.close().await;
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }
}
