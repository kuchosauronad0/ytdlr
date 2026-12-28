//! Identity: who is making this request, and what may they see.

pub mod oidc;
pub mod session;
pub mod tokens;

use crate::error::AppError;
use crate::state::AppState;
use anyhow::Result;
use axum::{
    async_trait,
    extract::{FromRequestParts, State},
    http::{header, request::Parts, HeaderMap, Request},
    middleware::Next,
    response::Response,
};
use chrono::Utc;
use oidc::AuthenticatedUser;
use sqlx::SqlitePool;
use uuid::Uuid;

/// The authenticated caller. Attached to the request by [`resolve_identity`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct Identity {
    pub user_id: String,
    pub username: String,
    pub is_admin: bool,
}

impl Identity {
    /// The owner filter to apply to queries: `None` for an admin, who sees
    /// everything, and `Some(user_id)` for everyone else.
    ///
    /// Routing every query through this keeps the privacy rule in one place
    /// instead of repeating an `is_admin` branch at each call site.
    pub fn scope(&self) -> Option<&str> {
        if self.is_admin {
            None
        } else {
            Some(self.user_id.as_str())
        }
    }
}

/// Rejects with 401 when the request carried no usable credential.
#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for Identity {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Identity>()
            .cloned()
            .ok_or(AppError::Unauthorized)
    }
}

/// An admin caller. Rejects with 403 for an authenticated non-admin, so the
/// difference between "log in" and "not allowed" stays visible to the client.
#[derive(Debug, Clone)]
pub struct Admin(pub Identity);

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for Admin {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let id = Identity::from_request_parts(parts, state).await?;
        if id.is_admin {
            Ok(Admin(id))
        } else {
            Err(AppError::Forbidden)
        }
    }
}

/// Annotate the request with an [`Identity`] when one can be established.
///
/// Deliberately does not reject: public routes (the UI shell, the login
/// endpoints, health) share this layer, and the `Identity` extractor is what
/// enforces access on the routes that need it.
pub async fn resolve_identity(
    State(state): State<AppState>,
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    // Only the headers are passed across the await: `axum::body::Body` is not
    // Sync, so holding a `&Request` over one would make this future non-Send
    // and the middleware would not satisfy tower's Service bound.
    if let Some(identity) = from_headers(&state, req.headers()).await {
        req.extensions_mut().insert(identity);
    }
    next.run(req).await
}

async fn from_headers(state: &AppState, headers: &HeaderMap) -> Option<Identity> {
    // A token identifies a script acting as its owner.
    let presented = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)?
                .to_str()
                .ok()?
                .strip_prefix("Bearer ")
                .map(|t| t.trim().to_string())
        });

    if let Some(token) = presented {
        match tokens::resolve(&state.pool, &token).await {
            Ok(Some(user_id)) => return load(&state.pool, &user_id).await,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!(error = %e, "resolving an API token failed");
                return None;
            }
        }
    }

    // Otherwise a browser session. The cookie travels automatically, which is
    // why media URLs need no credential in the query string.
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| cookie_value(raw, session::COOKIE))?;

    match session::resolve(&state.pool, &cookie).await {
        Ok(Some(user_id)) => load(&state.pool, &user_id).await,
        Ok(None) => None,
        Err(e) => {
            tracing::error!(error = %e, "resolving a session failed");
            None
        }
    }
}

/// Pull one cookie out of a `Cookie` header without pulling in a parser.
fn cookie_value(raw: &str, name: &str) -> Option<String> {
    raw.split(';')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| k.trim() == name)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

async fn load(pool: &SqlitePool, user_id: &str) -> Option<Identity> {
    let row: Option<(String, String, i64)> =
        sqlx::query_as("SELECT id, username, is_admin FROM users WHERE id = ?1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .ok()?;

    row.map(|(user_id, username, is_admin)| Identity {
        user_id,
        username,
        // SQLite has no boolean type; anything non-zero means admin.
        is_admin: is_admin != 0,
    })
}

/// Create or refresh the local record for someone who just signed in.
///
/// Keyed on the OIDC subject, not the username, so renaming an account in the
/// directory does not orphan its downloads. Admin status is rewritten on every
/// login, so removing someone from the admin group in Kanidm takes effect the
/// next time they sign in.
pub async fn upsert_user(pool: &SqlitePool, u: &AuthenticatedUser) -> Result<Identity> {
    let now = Utc::now().to_rfc3339();

    let existing: Option<(String,)> = sqlx::query_as("SELECT id FROM users WHERE subject = ?1")
        .bind(&u.subject)
        .fetch_optional(pool)
        .await?;

    let user_id = match existing {
        Some((id,)) => {
            sqlx::query(
                "UPDATE users SET username = ?1, display_name = ?2, email = ?3, \
                 is_admin = ?4, last_login = ?5 WHERE id = ?6",
            )
            .bind(&u.username)
            .bind(&u.display_name)
            .bind(&u.email)
            .bind(i64::from(u.is_admin))
            .bind(&now)
            .bind(&id)
            .execute(pool)
            .await?;
            id
        }
        None => {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO users (id, subject, username, display_name, email, is_admin, \
                 created_at, last_login) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            )
            .bind(&id)
            .bind(&u.subject)
            .bind(&u.username)
            .bind(&u.display_name)
            .bind(&u.email)
            .bind(i64::from(u.is_admin))
            .bind(&now)
            .execute(pool)
            .await?;
            tracing::info!(username = %u.username, admin = u.is_admin, "new user");
            id
        }
    };

    Ok(Identity {
        user_id,
        username: u.username.clone(),
        is_admin: u.is_admin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_parsing() {
        assert_eq!(
            cookie_value("a=1; ytdlr_session=abc123; b=2", "ytdlr_session").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            cookie_value("ytdlr_session=only", "ytdlr_session").as_deref(),
            Some("only")
        );
        // Must not match a cookie whose name merely contains the target.
        assert!(cookie_value("xytdlr_session=abc", "ytdlr_session").is_none());
        assert!(cookie_value("ytdlr_session=", "ytdlr_session").is_none());
        assert!(cookie_value("", "ytdlr_session").is_none());
        assert!(cookie_value("other=1", "ytdlr_session").is_none());
    }

    #[test]
    fn scope_is_none_only_for_admins() {
        let admin = Identity {
            user_id: "u1".into(),
            username: "alice".into(),
            is_admin: true,
        };
        let user = Identity {
            user_id: "u2".into(),
            username: "bob".into(),
            is_admin: false,
        };
        assert_eq!(admin.scope(), None);
        assert_eq!(user.scope(), Some("u2"));
    }
}
