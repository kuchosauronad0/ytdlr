//! Subscription poller.
//!
//! Ticks on a fixed interval, picks the subscriptions whose own interval has
//! elapsed, lists each one's recent uploads with `--flat-playlist` (cheap: one
//! request, no per-video extraction) and enqueues anything not already in
//! `seen_items`.

use crate::models::{Kind, Subscription};
use crate::state::{AppState, Event};
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

pub fn spawn(state: AppState) {
    tokio::spawn(async move { run(state).await });
}

async fn run(state: AppState) {
    let tick = std::time::Duration::from_secs(state.cfg.scheduler_tick_secs.max(10));
    tracing::info!(tick_secs = tick.as_secs(), "subscription scheduler started");
    // A short initial delay keeps boot logs readable and lets the HTTP server
    // come up before any network work starts.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;

    loop {
        if let Err(e) = tick_once(&state).await {
            tracing::error!(error = %e, "scheduler tick failed");
        }
        tokio::time::sleep(tick).await;
    }
}

async fn tick_once(state: &AppState) -> anyhow::Result<()> {
    let subs: Vec<Subscription> = sqlx::query_as("SELECT * FROM subscriptions WHERE enabled = 1")
        .fetch_all(&state.pool)
        .await?;

    let now = Utc::now();
    for sub in subs {
        if !due(&sub, now) {
            continue;
        }
        if let Err(e) = poll_subscription(state, &sub).await {
            tracing::warn!(sub = %sub.name, error = %e, "subscription poll failed");
            let _ = sqlx::query(
                "UPDATE subscriptions SET last_polled = ?1, last_error = ?2 WHERE id = ?3",
            )
            .bind(now.to_rfc3339())
            .bind(e.to_string())
            .bind(&sub.id)
            .execute(&state.pool)
            .await;
            state.emit(Event::Changed);
        }
    }
    Ok(())
}

fn due(sub: &Subscription, now: DateTime<Utc>) -> bool {
    match &sub.last_polled {
        None => true,
        Some(ts) => match DateTime::parse_from_rfc3339(ts) {
            Ok(t) => {
                now.signed_duration_since(t.with_timezone(&Utc))
                    >= Duration::minutes(sub.interval_mins.max(1))
            }
            Err(_) => true,
        },
    }
}

/// Poll one subscription and enqueue new items. Returns how many were added.
pub async fn poll_subscription(state: &AppState, sub: &Subscription) -> anyhow::Result<usize> {
    tracing::info!(sub = %sub.name, url = %sub.url, "polling subscription");

    let limit = if sub.fetch_limit > 0 {
        sub.fetch_limit
    } else {
        0
    };
    let info = state.ytdlp.list_playlist(&sub.url, limit).await?;
    let entries = info.entries.unwrap_or_default();

    // First poll with backfill off: record everything as seen without
    // downloading, so the subscription starts from "now" instead of pulling a
    // decade of back catalogue.
    let first_poll = sub.last_polled.is_none();
    let seed_only = first_poll && sub.backfill == 0;

    let now = Utc::now().to_rfc3339();
    let mut added = 0usize;

    for entry in entries {
        if entry.is_upcoming() {
            continue;
        }
        let Some(url) = entry.resolved_url() else {
            continue;
        };
        // Fall back to the URL as the dedupe key for extractors that give no id.
        let vid = entry.id.clone().unwrap_or_else(|| url.clone());

        let already: Option<(String,)> = sqlx::query_as(
            "SELECT video_id FROM seen_items WHERE subscription_id = ?1 AND video_id = ?2",
        )
        .bind(&sub.id)
        .bind(&vid)
        .fetch_optional(&state.pool)
        .await?;
        if already.is_some() {
            continue;
        }

        // Mark seen first. If the download then fails it stays visible in the
        // UI as an error the user can retry, rather than being re-enqueued on
        // every tick and hammering the site.
        sqlx::query(
            "INSERT OR IGNORE INTO seen_items (subscription_id, video_id, seen_at) \
             VALUES (?1, ?2, ?3)",
        )
        .bind(&sub.id)
        .bind(&vid)
        .bind(&now)
        .execute(&state.pool)
        .await?;

        if seed_only {
            continue;
        }

        sqlx::query(
            "INSERT INTO downloads (id, url, kind, status, title, thumbnail, duration, \
             quality, audio_format, subscription_id, video_id, created_at, user_id) \
             VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&url)
        .bind(Kind::parse(&sub.kind).as_str())
        .bind(entry.title.clone())
        .bind(entry.thumbnail.clone())
        .bind(entry.duration.map(|d| d.round() as i64))
        .bind(sub.quality.clone())
        .bind(sub.audio_format.clone())
        .bind(&sub.id)
        .bind(&vid)
        .bind(&now)
        // Items inherit the subscription's owner, so an automatic download is
        // visible to the person who asked for the channel and nobody else.
        .bind(&sub.user_id)
        .execute(&state.pool)
        .await?;
        added += 1;
    }

    sqlx::query("UPDATE subscriptions SET last_polled = ?1, last_error = NULL WHERE id = ?2")
        .bind(&now)
        .bind(&sub.id)
        .execute(&state.pool)
        .await?;

    if seed_only {
        tracing::info!(sub = %sub.name, "first poll seeded without backfill");
    } else if added > 0 {
        tracing::info!(sub = %sub.name, added, "enqueued new items");
    }

    state.emit(Event::Changed);
    if added > 0 {
        state.notify_work();
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub_with(last: Option<&str>, interval: i64) -> Subscription {
        Subscription {
            id: "s".into(),
            url: "u".into(),
            name: "n".into(),
            kind: "video".into(),
            quality: None,
            audio_format: None,
            enabled: 1,
            interval_mins: interval,
            fetch_limit: 10,
            backfill: 0,
            folder: None,
            last_polled: last.map(|s| s.to_string()),
            last_error: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            user_id: Some("u1".into()),
        }
    }

    #[test]
    fn never_polled_is_due() {
        assert!(due(&sub_with(None, 60), Utc::now()));
    }

    #[test]
    fn respects_interval() {
        let now = Utc::now();
        let recent = (now - Duration::minutes(5)).to_rfc3339();
        assert!(!due(&sub_with(Some(&recent), 60), now));

        let old = (now - Duration::minutes(90)).to_rfc3339();
        assert!(due(&sub_with(Some(&old), 60), now));
    }

    #[test]
    fn unparseable_timestamp_is_due() {
        assert!(due(&sub_with(Some("not a date"), 60), Utc::now()));
    }
}
