//! OpenID Connect login, targeting Kanidm.
//!
//! Authorisation Code flow with S256 PKCE, which Kanidm requires and does not
//! let a public client disable. ID tokens are signed with ES256 (Kanidm only
//! offers RS256 behind its legacy-crypto flag), and the signature, issuer,
//! audience, expiry and nonce are all checked by the `openidconnect` crate
//! rather than by hand.

use crate::config::OidcSettings;
use anyhow::{anyhow, bail, Context, Result};
use openidconnect::core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, IssuerUrl, Nonce, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
};
use tokio::sync::RwLock;

/// What a successful login tells us about the person.
#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    /// The `sub` claim: stable even if the directory username changes.
    pub subject: String,
    pub username: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub is_admin: bool,
    /// Kept for diagnostics, so a failed admin mapping can be explained.
    pub groups: Vec<String>,
}

/// The start of a login: where to send the browser, and what to remember.
#[derive(Debug)]
pub struct LoginStart {
    pub authorize_url: String,
    pub state: String,
    pub pkce_verifier: String,
    pub nonce: String,
}

pub struct Oidc {
    settings: OidcSettings,
    http: reqwest::Client,
    /// Discovery is deferred and cached: resolving it at boot would make
    /// ytdlr fail to start whenever the identity provider is merely slow or
    /// restarting, which on a single home server is a routine event.
    metadata: RwLock<Option<CoreProviderMetadata>>,
}

impl Oidc {
    pub fn new(settings: OidcSettings) -> Result<Self> {
        let mut builder = reqwest::ClientBuilder::new()
            // openidconnect's own guidance: never follow redirects on these
            // requests, so a hostile provider response cannot be used to
            // probe the network this server sits on.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(20));

        if let Some(ca) = &settings.ca_cert {
            let pem = std::fs::read(ca)
                .with_context(|| format!("reading oidc_ca_cert {}", ca.display()))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .with_context(|| format!("parsing oidc_ca_cert {} as PEM", ca.display()))?;
            builder = builder.add_root_certificate(cert);
        }
        if settings.accept_invalid_certs {
            tracing::warn!(
                "oidc_accept_invalid_certs is on: TLS to the identity provider is unverified"
            );
            builder = builder.danger_accept_invalid_certs(true);
        }

        Ok(Self {
            settings,
            http: builder.build().context("building the OIDC HTTP client")?,
            metadata: RwLock::new(None),
        })
    }

    pub fn settings(&self) -> &OidcSettings {
        &self.settings
    }

    async fn metadata(&self) -> Result<CoreProviderMetadata> {
        if let Some(md) = self.metadata.read().await.clone() {
            return Ok(md);
        }
        let issuer = IssuerUrl::new(self.settings.issuer.clone())
            .with_context(|| format!("oidc_issuer {:?} is not a URL", self.settings.issuer))?;

        let md = CoreProviderMetadata::discover_async(issuer, &self.http)
            .await
            .with_context(|| {
                format!(
                    "OIDC discovery failed against {}/.well-known/openid-configuration. \
                     Check the issuer URL, that the provider is reachable, and that its \
                     certificate is trusted (see oidc_ca_cert).",
                    self.settings.issuer.trim_end_matches('/')
                )
            })?;

        *self.metadata.write().await = Some(md.clone());
        tracing::info!(issuer = %self.settings.issuer, "OIDC discovery succeeded");
        Ok(md)
    }

    /// Build the client. Constructed per call rather than stored: the crate's
    /// typestate makes the concrete type impractical to name in a field, and
    /// building it costs nothing once the metadata is cached.
    fn client(
        &self,
        md: CoreProviderMetadata,
    ) -> Result<
        CoreClient<
            openidconnect::EndpointSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointMaybeSet,
            openidconnect::EndpointMaybeSet,
        >,
    > {
        Ok(CoreClient::from_provider_metadata(
            md,
            ClientId::new(self.settings.client_id.clone()),
            Some(ClientSecret::new(self.settings.client_secret.clone())),
        )
        .set_redirect_uri(
            RedirectUrl::new(self.settings.redirect_url.clone()).with_context(|| {
                format!("redirect URL {:?} is not a URL", self.settings.redirect_url)
            })?,
        ))
    }

    pub async fn begin_login(&self) -> Result<LoginStart> {
        let client = self.client(self.metadata().await?)?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();

        let mut req = client.authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        );
        // `openid` is implied by the flow; adding it again would duplicate it.
        for scope in self.settings.scopes.iter().filter(|s| *s != "openid") {
            req = req.add_scope(Scope::new(scope.clone()));
        }

        let (url, state, nonce) = req.set_pkce_challenge(challenge).url();

        Ok(LoginStart {
            authorize_url: url.to_string(),
            state: state.secret().clone(),
            pkce_verifier: verifier.secret().clone(),
            nonce: nonce.secret().clone(),
        })
    }

    /// Exchange the code and validate the resulting ID token.
    pub async fn complete_login(
        &self,
        code: &str,
        pkce_verifier: &str,
        nonce: &str,
    ) -> Result<AuthenticatedUser> {
        let client = self.client(self.metadata().await?)?;

        let tokens = client
            .exchange_code(AuthorizationCode::new(code.to_string()))?
            .set_pkce_verifier(PkceCodeVerifier::new(pkce_verifier.to_string()))
            .request_async(&self.http)
            .await
            .context("exchanging the authorisation code failed")?;

        let id_token = tokens.id_token().ok_or_else(|| {
            anyhow!(
                "the provider returned no ID token. For Kanidm this means the client has no \
                 scope map containing `openid`: \
                 kanidm system oauth2 update-scope-map <client> <group> openid profile email groups"
            )
        })?;

        // Signature, issuer, audience, expiry and nonce are all checked here.
        let claims = id_token
            .claims(&client.id_token_verifier(), &Nonce::new(nonce.to_string()))
            .context("the ID token failed validation")?;

        let subject = claims.subject().to_string();

        let username = claims
            .preferred_username()
            .map(|u| u.as_str().to_string())
            .or_else(|| claims.email().map(|e| e.as_str().to_string()))
            // Never empty: the subject is guaranteed present.
            .unwrap_or_else(|| subject.clone());

        let display_name = claims
            .name()
            .and_then(|n| n.get(None).or_else(|| n.iter().next().map(|(_, v)| v)))
            .map(|n| n.as_str().to_string());

        let email = claims.email().map(|e| e.as_str().to_string());

        // `groups` is not a standard OIDC claim, so the crate's typed claims
        // do not expose it. Rather than thread a custom AdditionalClaims type
        // through every generic parameter, read it from the token payload —
        // which is safe precisely because validation above already succeeded.
        let groups = groups_from_verified_token(&id_token.to_string());

        let is_admin = groups
            .iter()
            .any(|g| group_matches(g, &self.settings.admin_group));

        Ok(AuthenticatedUser {
            subject,
            username,
            display_name,
            email,
            is_admin,
            groups,
        })
    }
}

/// Read the `groups` claim out of an already-verified compact JWS.
///
/// Returns empty rather than failing: a missing claim means the client has no
/// `groups` scope map, which should cost the user admin rights, not their login.
fn groups_from_verified_token(compact: &str) -> Vec<String> {
    use base64::Engine;

    let Some(payload) = compact.split('.').nth(1) else {
        return Vec::new();
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };

    match json.get("groups") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        // Some providers emit a single space-separated string.
        Some(serde_json::Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

/// Does a claimed group match the configured admin group?
///
/// Kanidm's default `groups` scope emits each group twice, as a UUID and as
/// an SPN (`name@domain`), while `groups_name` emits bare names. Accept the
/// bare name, the full SPN, or the name part of an SPN so the operator does
/// not have to care which scope they mapped.
fn group_matches(claimed: &str, configured: &str) -> bool {
    let configured = configured.trim();
    if configured.is_empty() {
        return false;
    }
    let claimed = claimed.trim();
    claimed.eq_ignore_ascii_case(configured)
        || claimed
            .split('@')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case(configured))
}

/// Validate settings without performing any network I/O.
pub fn preflight(settings: &OidcSettings) -> Result<()> {
    IssuerUrl::new(settings.issuer.clone())
        .map_err(|e| anyhow!("oidc_issuer {:?} is not a valid URL: {e}", settings.issuer))?;
    RedirectUrl::new(settings.redirect_url.clone()).map_err(|e| {
        anyhow!(
            "public_url produced an invalid redirect URL {:?}: {e}",
            settings.redirect_url
        )
    })?;
    if !settings.public_url.starts_with("https://")
        && !settings.public_url.starts_with("http://localhost")
        && !settings.public_url.starts_with("http://127.0.0.1")
    {
        bail!(
            "public_url {:?} must be https (or localhost for testing): session cookies are \
             issued with the Secure flag and browsers will discard them over plain http",
            settings.public_url
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_group_matches_name_and_spn() {
        assert!(group_matches("ytdlr_admins", "ytdlr_admins"));
        assert!(group_matches(
            "ytdlr_admins@idm.example.com",
            "ytdlr_admins"
        ));
        assert!(group_matches("YTDLR_Admins", "ytdlr_admins"));

        assert!(!group_matches("ytdlr_users", "ytdlr_admins"));
        assert!(!group_matches("other@idm.example.com", "ytdlr_admins"));
        // A UUID entry from the default `groups` scope must not match.
        assert!(!group_matches(
            "5f0b8a2e-1c3d-4e5f-9a7b-2c4d6e8f0a1b",
            "ytdlr_admins"
        ));
        assert!(!group_matches("anything", ""));
    }

    #[test]
    fn groups_parsed_from_a_token_payload() {
        use base64::Engine;
        let payload = serde_json::json!({
            "sub": "abc",
            "groups": ["ytdlr_admins@idm.example.com", "uuid-1111"]
        });
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).unwrap());
        let compact = format!("header.{encoded}.signature");

        let groups = groups_from_verified_token(&compact);
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().any(|g| g.starts_with("ytdlr_admins@")));
    }

    #[test]
    fn a_token_without_groups_yields_none_rather_than_failing() {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&serde_json::json!({ "sub": "abc" })).unwrap());
        assert!(groups_from_verified_token(&format!("h.{encoded}.s")).is_empty());
        // Malformed input must not panic.
        assert!(groups_from_verified_token("not-a-jwt").is_empty());
        assert!(groups_from_verified_token("h.!!!!.s").is_empty());
    }

    fn settings(public_url: &str) -> OidcSettings {
        OidcSettings {
            issuer: "https://idm.example.com/oauth2/openid/ytdlr".into(),
            client_id: "ytdlr".into(),
            client_secret: "secret".into(),
            public_url: public_url.into(),
            redirect_url: format!("{public_url}/auth/callback"),
            scopes: vec!["openid".into(), "groups".into()],
            admin_group: "ytdlr_admins".into(),
            ca_cert: None,
            accept_invalid_certs: false,
        }
    }

    #[test]
    fn preflight_requires_https_outside_localhost() {
        assert!(preflight(&settings("https://ytdlr.example.com")).is_ok());
        assert!(preflight(&settings("http://localhost:8080")).is_ok());
        assert!(preflight(&settings("http://ytdlr.example.com")).is_err());
    }
}

/// Exercises the login handshake against a provider we control.
///
/// There is no Kanidm instance in CI, and the parts most likely to be wrong
/// are exactly the ones that only appear end to end: discovery, the JWKS
/// fetch, ES256 signature verification, and the issuer/audience/expiry/nonce
/// checks. So a minimal OIDC provider is stood up here, signing with a
/// throwaway P-256 key, and the real `complete_login` is pointed at it.
#[cfg(test)]
mod handshake {
    use super::*;
    use axum::{
        routing::{get, post},
        Json, Router,
    };
    use serde_json::json;
    use std::sync::Arc;

    // Test-only key material. Generated for this test and used nowhere else.
    const EC_PRIVATE_PKCS8: &str = "-----BEGIN PRIVATE KEY-----\n\
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgDTfAeVXiF9+zro6K\n\
pS/nkk+4SgNUQKIQe2aDzSJF3VChRANCAATSBVGMkgS+gAhI2wCWYnw3masjeQlE\n\
smD7ylXgAG/kfvAiiVySb+5wDWHlHYYS4w3vQ+EHMF5Pzy/UeSMnzZPD\n\
-----END PRIVATE KEY-----\n";
    const JWK_X: &str = "0gVRjJIEvoAISNsAlmJ8N5mrI3kJRLJg-8pV4ABv5H4";
    const JWK_Y: &str = "8CKJXJJv7nANYeUdhhLjDe9D4QcwXk_PL9R5IyfNk8M";
    const KID: &str = "test-key-1";

    const CLIENT_ID: &str = "ytdlr";
    const SUBJECT: &str = "7f3a1c20-0000-4000-8000-000000000001";

    #[derive(Clone)]
    struct Provider {
        issuer: String,
        /// Claims the /token endpoint will mint, so each test can shape them.
        nonce: String,
        groups: Vec<String>,
        /// Seconds from now; negative mints an already-expired token.
        expires_in: i64,
        audience: String,
    }

    fn id_token(p: &Provider) -> String {
        let now = chrono::Utc::now().timestamp();
        let claims = json!({
            "iss": p.issuer,
            "aud": p.audience,
            "sub": SUBJECT,
            "iat": now,
            "exp": now + p.expires_in,
            "nonce": p.nonce,
            "preferred_username": "alice",
            "name": "Alice Example",
            "email": "alice@example.test",
            "email_verified": true,
            "groups": p.groups,
        });

        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
        header.kid = Some(KID.to_string());
        let key = jsonwebtoken::EncodingKey::from_ec_pem(EC_PRIVATE_PKCS8.as_bytes())
            .expect("test key should parse");
        jsonwebtoken::encode(&header, &claims, &key).expect("signing should succeed")
    }

    /// Bind a provider on a random port and return its issuer URL.
    async fn spawn(mut p: Provider) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");
        p.issuer = issuer.clone();
        if p.audience.is_empty() {
            p.audience = CLIENT_ID.to_string();
        }
        let state = Arc::new(p);

        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get({
                    let s = state.clone();
                    move || {
                        let s = s.clone();
                        async move {
                            Json(json!({
                                "issuer": s.issuer,
                                "authorization_endpoint": format!("{}/authorize", s.issuer),
                                "token_endpoint": format!("{}/token", s.issuer),
                                "jwks_uri": format!("{}/jwks", s.issuer),
                                "response_types_supported": ["code"],
                                "subject_types_supported": ["public"],
                                "id_token_signing_alg_values_supported": ["ES256"],
                                "scopes_supported": ["openid", "profile", "email", "groups"],
                                "claims_supported": ["sub", "preferred_username", "email", "groups"],
                                "code_challenge_methods_supported": ["S256"],
                            }))
                        }
                    }
                }),
            )
            .route(
                "/jwks",
                get(|| async {
                    Json(json!({
                        "keys": [{
                            "kty": "EC", "crv": "P-256", "use": "sig",
                            "alg": "ES256", "kid": KID, "x": JWK_X, "y": JWK_Y,
                        }]
                    }))
                }),
            )
            .route(
                "/token",
                post({
                    let s = state.clone();
                    move || {
                        let s = s.clone();
                        async move {
                            Json(json!({
                                "access_token": "test-access-token",
                                "token_type": "Bearer",
                                "expires_in": 3600,
                                "id_token": id_token(&s),
                            }))
                        }
                    }
                }),
            );

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Let the listener come up before the first request.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        issuer
    }

    fn oidc_for(issuer: &str, admin_group: &str) -> Oidc {
        Oidc::new(OidcSettings {
            issuer: issuer.to_string(),
            client_id: CLIENT_ID.into(),
            client_secret: "test-secret".into(),
            public_url: "http://localhost:8080".into(),
            redirect_url: "http://localhost:8080/auth/callback".into(),
            scopes: vec![
                "openid".into(),
                "profile".into(),
                "email".into(),
                "groups".into(),
            ],
            admin_group: admin_group.to_string(),
            ca_cert: None,
            accept_invalid_certs: false,
        })
        .expect("client should build")
    }

    fn provider(nonce: &str, groups: &[&str]) -> Provider {
        Provider {
            issuer: String::new(),
            nonce: nonce.to_string(),
            groups: groups.iter().map(|g| g.to_string()).collect(),
            expires_in: 300,
            audience: String::new(),
        }
    }

    #[tokio::test]
    async fn a_valid_login_yields_the_user_and_maps_the_admin_group() {
        let issuer = spawn(provider(
            "nonce-abc",
            &[
                "ytdlr_admins@idm.test",
                "11111111-2222-3333-4444-555555555555",
            ],
        ))
        .await;

        let user = oidc_for(&issuer, "ytdlr_admins")
            .complete_login("any-code", "any-verifier", "nonce-abc")
            .await
            .expect("login should succeed");

        assert_eq!(user.subject, SUBJECT);
        assert_eq!(user.username, "alice");
        assert_eq!(user.display_name.as_deref(), Some("Alice Example"));
        assert_eq!(user.email.as_deref(), Some("alice@example.test"));
        assert!(user.is_admin, "SPN form of the admin group should match");
    }

    #[tokio::test]
    async fn a_user_outside_the_admin_group_is_not_an_admin() {
        let issuer = spawn(provider("n1", &["ytdlr_users@idm.test"])).await;

        let user = oidc_for(&issuer, "ytdlr_admins")
            .complete_login("c", "v", "n1")
            .await
            .expect("login should succeed");

        assert!(!user.is_admin);
        assert_eq!(user.groups.len(), 1);
    }

    #[tokio::test]
    async fn a_token_with_no_groups_claim_still_logs_in() {
        let issuer = spawn(provider("n2", &[])).await;

        let user = oidc_for(&issuer, "ytdlr_admins")
            .complete_login("c", "v", "n2")
            .await
            .expect("a missing groups claim must not block sign-in");

        assert!(!user.is_admin);
        assert!(user.groups.is_empty());
    }

    #[tokio::test]
    async fn a_replayed_or_mismatched_nonce_is_rejected() {
        // The provider mints "real-nonce"; we claim to have sent another.
        let issuer = spawn(provider("real-nonce", &[])).await;

        let err = oidc_for(&issuer, "ytdlr_admins")
            .complete_login("c", "v", "attacker-nonce")
            .await
            .expect_err("a nonce mismatch must fail validation");

        let msg = format!("{err:#}").to_lowercase();
        assert!(msg.contains("nonce") || msg.contains("validation"), "{msg}");
    }

    #[tokio::test]
    async fn an_expired_token_is_rejected() {
        let mut p = provider("n3", &[]);
        p.expires_in = -600;
        let issuer = spawn(p).await;

        let err = oidc_for(&issuer, "ytdlr_admins")
            .complete_login("c", "v", "n3")
            .await
            .expect_err("an expired ID token must fail validation");

        let msg = format!("{err:#}").to_lowercase();
        assert!(
            msg.contains("expire") || msg.contains("validation"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn a_token_for_another_audience_is_rejected() {
        let mut p = provider("n4", &[]);
        p.audience = "some-other-client".into();
        let issuer = spawn(p).await;

        let err = oidc_for(&issuer, "ytdlr_admins")
            .complete_login("c", "v", "n4")
            .await
            .expect_err("an ID token minted for another client must be refused");

        let msg = format!("{err:#}").to_lowercase();
        assert!(
            msg.contains("audience") || msg.contains("validation"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn discovery_failure_explains_itself() {
        // Nothing is listening here.
        let err = oidc_for("http://127.0.0.1:1", "ytdlr_admins")
            .complete_login("c", "v", "n")
            .await
            .expect_err("discovery against a dead port must fail");

        let msg = format!("{err:#}");
        assert!(msg.contains("discovery"), "{msg}");
        assert!(msg.contains("well-known"), "{msg}");
    }
}
