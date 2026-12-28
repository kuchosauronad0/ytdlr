//! Login, logout, account and admin endpoints.

use crate::auth::{self, oidc, session, tokens, Admin, Identity};
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Json,
};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::json;

/// Authorisation codes are redeemed within seconds; anything older is a
/// stale or replayed attempt.
const FLOW_TTL_MINUTES: i64 = 10;

fn set_cookie(value: &str, max_age_secs: i64, secure: bool, path: &str) -> String {
    // SameSite=Lax: the cookie must survive the top-level redirect back from
    // the identity provider, but should not ride along on cross-site requests.
    // Path is the app's own prefix, so on a shared domain the cookie is not
    // sent to every other service hosted beside it.
    let mut c = format!(
        "{}={}; Path={}; HttpOnly; SameSite=Lax; Max-Age={}",
        session::COOKIE,
        value,
        path,
        max_age_secs
    );
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// Send the browser to the identity provider.
pub async fn login(State(state): State<AppState>) -> AppResult<Response> {
    let Some(oidc) = state.oidc.as_ref() else {
        return Err(AppError::Conflict(
            "authentication is not configured on this server".into(),
        ));
    };

    let start = oidc
        .begin_login()
        .await
        .map_err(|e| AppError::Conflict(format!("could not start login: {e}")))?;

    // The PKCE verifier and nonce must survive the round trip but must not be
    // handed to the browser, so they live server-side keyed by state.
    sqlx::query(
        "INSERT INTO auth_flows (state, pkce_verifier, nonce, created_at) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(&start.state)
    .bind(&start.pkce_verifier)
    .bind(&start.nonce)
    .bind(Utc::now().to_rfc3339())
    .execute(&state.pool)
    .await?;

    // Opportunistic cleanup; cheap and keeps the table from growing.
    let cutoff = (Utc::now() - Duration::minutes(FLOW_TTL_MINUTES * 6)).to_rfc3339();
    let _ = sqlx::query("DELETE FROM auth_flows WHERE created_at < ?1")
        .bind(cutoff)
        .execute(&state.pool)
        .await;

    Ok(Redirect::temporary(&start.authorize_url).into_response())
}

#[derive(Debug, Deserialize)]
pub struct Callback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// Where the provider sends the browser back to.
pub async fn callback(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> AppResult<Response> {
    let Some(oidc) = st.oidc.as_ref() else {
        return Err(AppError::Conflict(
            "authentication is not configured on this server".into(),
        ));
    };

    if let Some(err) = q.error {
        let detail = q.error_description.unwrap_or_default();
        return Err(AppError::BadRequest(format!(
            "the identity provider refused the login: {err} {detail}"
        )));
    }

    let (Some(code), Some(flow_state)) = (q.code, q.state) else {
        return Err(AppError::BadRequest(
            "the callback is missing its code or state parameter".into(),
        ));
    };

    // Consume the flow: a state value is single-use, so a replayed callback
    // finds nothing and is rejected.
    let row: Option<(String, String, String)> = sqlx::query_as(
        "DELETE FROM auth_flows WHERE state = ?1 RETURNING pkce_verifier, nonce, created_at",
    )
    .bind(&flow_state)
    .fetch_optional(&st.pool)
    .await?;

    let Some((verifier, nonce, created_at)) = row else {
        return Err(AppError::BadRequest(
            "this login attempt is unknown or has already been used; please start again".into(),
        ));
    };

    let fresh = DateTime::parse_from_rfc3339(&created_at)
        .map(|t| {
            Utc::now().signed_duration_since(t.with_timezone(&Utc))
                <= Duration::minutes(FLOW_TTL_MINUTES)
        })
        .unwrap_or(false);
    if !fresh {
        return Err(AppError::BadRequest(
            "this login attempt expired; please start again".into(),
        ));
    }

    let user = oidc
        .complete_login(&code, &verifier, &nonce)
        .await
        .map_err(|e| AppError::Conflict(format!("login failed: {e}")))?;

    if !user.is_admin && user.groups.is_empty() {
        tracing::warn!(
            username = %user.username,
            "the ID token carried no groups claim, so nobody can be an admin. Add the groups \
             scope: kanidm system oauth2 update-scope-map <client> <group> openid profile email groups"
        );
    }

    let identity = auth::upsert_user(&st.pool, &user).await?;

    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(200).collect::<String>());

    let sid = session::create(
        &st.pool,
        &identity.user_id,
        st.cfg.session_ttl_hours,
        agent.as_deref(),
    )
    .await?;

    tracing::info!(username = %identity.username, admin = identity.is_admin, "signed in");

    let cookie = set_cookie(
        &sid,
        st.cfg.session_ttl_hours.clamp(1, 24 * 365) * 3600,
        st.cfg.cookie_secure,
        &st.cfg.cookie_path(),
    );

    Ok((
        StatusCode::SEE_OTHER,
        [
            (header::SET_COOKIE, cookie),
            // Back to the app's own root, which under a sub-path is the prefix.
            (
                header::LOCATION,
                format!("{}/", st.cfg.normalized_base_path()),
            ),
        ],
    )
        .into_response())
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Response> {
    if let Some(raw) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        if let Some(v) = raw
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim() == session::COOKIE)
            .map(|(_, v)| v.trim().to_string())
        {
            let _ = session::destroy(&state.pool, &v).await;
        }
    }

    // Max-Age=0 clears it regardless of what the browser held.
    Ok((
        StatusCode::OK,
        [(
            header::SET_COOKIE,
            set_cookie("", 0, state.cfg.cookie_secure, &state.cfg.cookie_path()),
        )],
        Json(json!({ "ok": true })),
    )
        .into_response())
}

/// Who am I? Also tells an unauthenticated client that login is available.
pub async fn me(State(state): State<AppState>, id: Identity) -> AppResult<impl IntoResponse> {
    let row: Option<(String, Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT username, display_name, email, created_at FROM users WHERE id = ?1")
            .bind(&id.user_id)
            .fetch_optional(&state.pool)
            .await?;

    let (username, display_name, email, created_at) = row.ok_or(AppError::NotFound)?;

    Ok(Json(json!({
        "user_id": id.user_id,
        "username": username,
        "display_name": display_name,
        "email": email,
        "is_admin": id.is_admin,
        "created_at": created_at,
    })))
}

/// Advertised to anonymous clients so the UI knows what to offer.
pub async fn auth_info(State(state): State<AppState>) -> impl IntoResponse {
    Json(json!({
        "configured": state.oidc.is_some(),
        "login_url": format!("{}/auth/login", state.cfg.normalized_base_path()),
        "provider": state
            .oidc
            .as_ref()
            .map(|o| o.settings().issuer.clone()),
    }))
}

// ───────────────────────────── API tokens ─────────────────────────────

pub async fn list_tokens(
    State(state): State<AppState>,
    id: Identity,
) -> AppResult<impl IntoResponse> {
    Ok(Json(
        tokens::list(&state.pool, &id.user_id)
            .await
            .map_err(AppError::Other)?,
    ))
}

#[derive(Debug, Deserialize)]
pub struct NewToken {
    pub name: Option<String>,
}

pub async fn create_token(
    State(state): State<AppState>,
    id: Identity,
    Json(req): Json<NewToken>,
) -> AppResult<impl IntoResponse> {
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("script")
        .chars()
        .take(60)
        .collect::<String>();

    let (token, plaintext) = tokens::create(&state.pool, &id.user_id, &name)
        .await
        .map_err(AppError::Other)?;

    // The only time the plaintext exists outside the caller's hands.
    Ok(Json(json!({ "token": token, "secret": plaintext })))
}

pub async fn revoke_token(
    State(state): State<AppState>,
    id: Identity,
    Path(token_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if tokens::revoke(&state.pool, &id.user_id, &token_id)
        .await
        .map_err(AppError::Other)?
    {
        Ok(Json(json!({ "ok": true })))
    } else {
        Err(AppError::NotFound)
    }
}

// ───────────────────────────── admin ─────────────────────────────

pub async fn list_users(
    State(state): State<AppState>,
    Admin(_): Admin,
) -> AppResult<impl IntoResponse> {
    #[derive(serde::Serialize, sqlx::FromRow)]
    struct Row {
        id: String,
        username: String,
        display_name: Option<String>,
        email: Option<String>,
        is_admin: i64,
        created_at: String,
        last_login: Option<String>,
        downloads: i64,
        subscriptions: i64,
    }

    let users: Vec<Row> = sqlx::query_as(
        "SELECT u.id, u.username, u.display_name, u.email, u.is_admin, u.created_at, \
                u.last_login, \
                (SELECT COUNT(*) FROM downloads d WHERE d.user_id = u.id)     AS downloads, \
                (SELECT COUNT(*) FROM subscriptions s WHERE s.user_id = u.id) AS subscriptions \
         FROM users u ORDER BY u.username COLLATE NOCASE",
    )
    .fetch_all(&state.pool)
    .await?;

    let unowned_downloads: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM downloads WHERE user_id IS NULL")
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);
    let unowned_subscriptions: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM subscriptions WHERE user_id IS NULL")
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);

    Ok(Json(json!({
        "users": users,
        "unowned": {
            "downloads": unowned_downloads,
            "subscriptions": unowned_subscriptions,
        }
    })))
}

/// Remove a user. Their sessions and tokens go with them; their downloads
/// become unowned rather than being deleted, so no media is lost by accident.
pub async fn delete_user(
    State(state): State<AppState>,
    Admin(admin): Admin,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if user_id == admin.user_id {
        return Err(AppError::BadRequest(
            "you cannot remove your own account".into(),
        ));
    }

    let n = sqlx::query("DELETE FROM users WHERE id = ?1")
        .bind(&user_id)
        .execute(&state.pool)
        .await?
        .rows_affected();

    if n == 0 {
        return Err(AppError::NotFound);
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct ClaimUnowned {
    pub user_id: String,
}

/// Adopt everything left over from before this instance had users.
///
/// Upgrading from the single-user build leaves rows with no owner, visible
/// only to admins. This hands them to a chosen account in one step.
pub async fn claim_unowned(
    State(state): State<AppState>,
    Admin(_): Admin,
    Json(req): Json<ClaimUnowned>,
) -> AppResult<impl IntoResponse> {
    let exists: Option<(String,)> = sqlx::query_as("SELECT id FROM users WHERE id = ?1")
        .bind(&req.user_id)
        .fetch_optional(&state.pool)
        .await?;
    if exists.is_none() {
        return Err(AppError::BadRequest("no such user".into()));
    }

    let d = sqlx::query("UPDATE downloads SET user_id = ?1 WHERE user_id IS NULL")
        .bind(&req.user_id)
        .execute(&state.pool)
        .await?
        .rows_affected();

    let s = sqlx::query("UPDATE subscriptions SET user_id = ?1 WHERE user_id IS NULL")
        .bind(&req.user_id)
        .execute(&state.pool)
        .await?
        .rows_affected();

    tracing::info!(user_id = %req.user_id, downloads = d, subscriptions = s, "claimed unowned items");
    Ok(Json(json!({ "downloads": d, "subscriptions": s })))
}

/// Validate settings at startup without any network access.
pub fn preflight(settings: &crate::config::OidcSettings) -> anyhow::Result<()> {
    oidc::preflight(settings)
}
