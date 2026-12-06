use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::path::Path;
use std::str::FromStr;

pub async fn connect(path: &Path) -> Result<SqlitePool> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating data dir {}", parent.display()))?;
    }

    let url = format!("sqlite://{}", path.display());
    let opts = SqliteConnectOptions::from_str(&url)?
        .create_if_missing(true)
        .busy_timeout(std::time::Duration::from_secs(15))
        .foreign_keys(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal);

    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await
        .with_context(|| format!("opening database {}", path.display()))?;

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
