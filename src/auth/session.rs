//! Server-side sessions.
//!
//! The cookie carries an opaque random id and nothing else: no identity, no
//! privileges, nothing to tamper with. Only the id's hash is stored, so a
//! database disclosure does not hand over live sessions.

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

pub const COOKIE: &str = "ytdlr_session";

fn hash(id: &str) -> String {
    let mut h = Sha256::new();
    h.update(id.as_bytes());
    format!("{:x}", h.finalize())
}

fn generate() -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// Start a session and return the value to put in the cookie.
pub async fn create(
    pool: &SqlitePool,
    user_id: &str,
    ttl_hours: i64,
    user_agent: Option<&str>,
) -> Result<String> {
    let id = generate();
    let now = Utc::now();
    let expires = now + Duration::hours(ttl_hours.clamp(1, 24 * 365));

    sqlx::query(
        "INSERT INTO sessions (id, user_id, created_at, expires_at, user_agent) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(hash(&id))
    .bind(user_id)
    .bind(now.to_rfc3339())
    .bind(expires.to_rfc3339())
    .bind(user_agent)
    .execute(pool)
    .await?;

    Ok(id)
}

/// Resolve a cookie value to a user id, treating an expired row as absent.
pub async fn resolve(pool: &SqlitePool, cookie_value: &str) -> Result<Option<String>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT user_id, expires_at FROM sessions WHERE id = ?1")
            .bind(hash(cookie_value))
            .fetch_optional(pool)
            .await?;

    let Some((user_id, expires_at)) = row else {
        return Ok(None);
    };

    let expired = DateTime::parse_from_rfc3339(&expires_at)
        .map(|t| t.with_timezone(&Utc) <= Utc::now())
        // An unparseable expiry is treated as expired rather than eternal.
        .unwrap_or(true);

    if expired {
        let _ = destroy(pool, cookie_value).await;
        return Ok(None);
    }

    Ok(Some(user_id))
}

pub async fn destroy(pool: &SqlitePool, cookie_value: &str) -> Result<()> {
    sqlx::query("DELETE FROM sessions WHERE id = ?1")
        .bind(hash(cookie_value))
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn purge_expired(pool: &SqlitePool) -> Result<u64> {
    Ok(sqlx::query("DELETE FROM sessions WHERE expires_at <= ?1")
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await?
        .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_random_and_stored_hashed() {
        let a = generate();
        assert_ne!(a, generate());
        assert_ne!(hash(&a), a, "the cookie value must not be the stored key");
        assert_eq!(hash(&a).len(), 64);
    }
}
