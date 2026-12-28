//! Per-user API tokens for scripts.
//!
//! Only the SHA-256 of a token is stored, so the database never holds a
//! usable credential. The plaintext is shown to the user exactly once, at
//! creation.

use anyhow::Result;
use chrono::Utc;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

/// Distinguishes a ytdlr token from other secrets at a glance, and lets
/// secret scanners recognise one.
const PREFIX: &str = "ytdlr_pat_";

pub fn hash(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    format!("{:x}", h.finalize())
}

fn generate() -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    use base64::Engine;
    format!(
        "{PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    )
}

#[derive(Debug, serde::Serialize, sqlx::FromRow)]
pub struct ApiToken {
    pub id: String,
    pub name: String,
    pub hint: String,
    pub created_at: String,
    pub last_used: Option<String>,
}

/// Mint a token. The returned plaintext is not recoverable afterwards.
pub async fn create(pool: &SqlitePool, user_id: &str, name: &str) -> Result<(ApiToken, String)> {
    let token = generate();
    let digest = hash(&token);
    // Enough to tell tokens apart in a list, too little to be useful.
    let hint = token.chars().skip(PREFIX.len()).take(6).collect::<String>();
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_hash, hint, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(name)
    .bind(&digest)
    .bind(&hint)
    .bind(&now)
    .execute(pool)
    .await?;

    Ok((
        ApiToken {
            id,
            name: name.to_string(),
            hint,
            created_at: now,
            last_used: None,
        },
        token,
    ))
}

pub async fn list(pool: &SqlitePool, user_id: &str) -> Result<Vec<ApiToken>> {
    Ok(sqlx::query_as(
        "SELECT id, name, hint, created_at, last_used FROM api_tokens \
         WHERE user_id = ?1 ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// Revoke one of `user_id`'s tokens. Scoped by user so an id from elsewhere
/// cannot be used to revoke someone else's token.
pub async fn revoke(pool: &SqlitePool, user_id: &str, id: &str) -> Result<bool> {
    let n = sqlx::query("DELETE FROM api_tokens WHERE id = ?1 AND user_id = ?2")
        .bind(id)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(n > 0)
}

/// Resolve a presented token to its owner, and record the use.
pub async fn resolve(pool: &SqlitePool, token: &str) -> Result<Option<String>> {
    if !token.starts_with(PREFIX) {
        return Ok(None);
    }
    let digest = hash(token);
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT id, user_id FROM api_tokens WHERE token_hash = ?1")
            .bind(&digest)
            .fetch_optional(pool)
            .await?;

    let Some((id, user_id)) = row else {
        return Ok(None);
    };

    // Best-effort: a failure here must not deny an otherwise valid request.
    let _ = sqlx::query("UPDATE api_tokens SET last_used = ?1 WHERE id = ?2")
        .bind(Utc::now().to_rfc3339())
        .bind(&id)
        .execute(pool)
        .await;

    Ok(Some(user_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_prefixed_distinct_and_long() {
        let a = generate();
        let b = generate();
        assert!(a.starts_with(PREFIX));
        assert_ne!(a, b, "tokens must not repeat");
        // 32 bytes of entropy, base64url without padding.
        assert!(a.len() > PREFIX.len() + 40, "{a}");
    }

    #[test]
    fn hashing_is_stable_and_not_the_token() {
        let t = generate();
        assert_eq!(hash(&t), hash(&t));
        assert_ne!(hash(&t), t);
        assert_eq!(hash(&t).len(), 64, "sha256 hex");
        assert_ne!(hash("a"), hash("b"));
    }
}
