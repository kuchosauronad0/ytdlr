use anyhow::Result;
use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Lenient deserializers for settings that arrive as environment variables.
///
/// Figment infers types from env values, so `YTDLR_DEFAULT_QUALITY=1080`
/// arrives as an integer and `YTDLR_API_KEY=12345678` as a number, both of
/// which would otherwise fail against a `String` field. Everything in the
/// environment is really a string, so accept the scalar forms and render them
/// back to one.
mod lenient {
    use serde::de::{self, Deserializer, SeqAccess, Visitor};
    use std::fmt;

    struct Scalar;

    impl Visitor<'_> for Scalar {
        type Value = String;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a string, or a number or boolean readable as one")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<String, E> {
            Ok(v.to_owned())
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<String, E> {
            Ok(v)
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_f64<E: de::Error>(self, v: f64) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_bool<E: de::Error>(self, v: bool) -> Result<String, E> {
            Ok(v.to_string())
        }
    }

    pub fn string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        d.deserialize_any(Scalar)
    }

    pub fn opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        struct OptScalar;

        impl<'de> Visitor<'de> for OptScalar {
            type Value = Option<String>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an optional string")
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_any(Scalar).map(Some)
            }
            // Some providers hand the bare value straight over.
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Some(v.to_owned()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Some(v.to_string()))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Some(v.to_string()))
            }
        }

        d.deserialize_option(OptScalar)
    }

    /// A list, or a single comma-separated string: `YTDLR_EXTRA_ARGS` cannot
    /// be an array in the environment.
    pub fn string_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        struct VecScalar;

        impl<'de> Visitor<'de> for VecScalar {
            type Value = Vec<String>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a list of strings, or one comma-separated string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(v) = seq.next_element::<String>()? {
                    out.push(v);
                }
                Ok(out)
            }
        }

        d.deserialize_any(VecScalar)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Address to bind the HTTP server to.
    #[serde(deserialize_with = "lenient::string")]
    pub bind: String,
    /// Root directory for finished media.
    pub download_dir: PathBuf,
    /// Subdirectory under `download_dir` for video downloads.
    #[serde(deserialize_with = "lenient::string")]
    pub video_subdir: String,
    /// Subdirectory under `download_dir` for audio-only downloads.
    #[serde(deserialize_with = "lenient::string")]
    pub audio_subdir: String,
    /// Where the SQLite database lives.
    pub data_dir: PathBuf,
    /// Path to the yt-dlp binary.
    #[serde(deserialize_with = "lenient::string")]
    pub ytdlp_path: String,
    /// Path to ffmpeg, handed to yt-dlp for muxing/extraction.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub ffmpeg_path: Option<String>,
    /// How many downloads may run at once.
    pub concurrency: usize,
    /// Default video format selector.
    #[serde(deserialize_with = "lenient::string")]
    pub default_quality: String,
    /// Default audio codec for audio-only downloads.
    #[serde(deserialize_with = "lenient::string")]
    pub default_audio_format: String,
    /// Embed metadata and thumbnails into output files.
    pub embed_metadata: bool,
    /// Write .srt subtitles alongside video downloads.
    pub write_subtitles: bool,
    /// Subtitle languages to request when `write_subtitles` is on.
    #[serde(deserialize_with = "lenient::string")]
    pub subtitle_langs: String,
    /// Output filename template (yt-dlp syntax).
    #[serde(deserialize_with = "lenient::string")]
    pub output_template: String,
    /// Optional cookies.txt passed to yt-dlp for age/region-gated media.
    pub cookies_file: Option<PathBuf>,
    /// Extra raw arguments appended to every yt-dlp invocation.
    #[serde(default, deserialize_with = "lenient::string_vec")]
    pub extra_args: Vec<String>,
    /// Rate limit handed to yt-dlp, e.g. "2M". Empty = unlimited.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub rate_limit: Option<String>,
    /// OIDC issuer URL. For Kanidm this is the per-client OpenID issuer,
    /// e.g. `https://idm.example.com/oauth2/openid/ytdlr`. Discovery appends
    /// `/.well-known/openid-configuration`.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub oidc_issuer: Option<String>,
    /// OAuth2 client id, as registered with `kanidm system oauth2 create`.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub oidc_client_id: Option<String>,
    /// Client secret from `kanidm system oauth2 show-basic-secret`.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub oidc_client_secret: Option<String>,
    /// The externally reachable base URL of this instance, used to build the
    /// redirect URI. Must match the URL registered with the provider.
    /// Include the sub-path when served under one, e.g.
    /// `https://example.com/ytdlr`.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub public_url: Option<String>,
    /// URL prefix this instance is served under, when it sits behind a
    /// reverse proxy at a sub-path rather than at a domain root. Empty means
    /// the root. Routes are always mounted at `/`, so the proxy is expected
    /// to strip this prefix; it exists so the UI emits correctly-prefixed
    /// URLs and the session cookie is scoped to this app alone.
    #[serde(deserialize_with = "lenient::string")]
    pub base_path: String,
    /// Scopes to request. `openid` is mandatory for OIDC; `groups` is needed
    /// for admin mapping.
    #[serde(deserialize_with = "lenient::string")]
    pub oidc_scopes: String,
    /// Members of this group become admins. Matched against the `groups`
    /// claim by bare name or by SPN (`name@domain`).
    #[serde(deserialize_with = "lenient::string")]
    pub oidc_admin_group: String,
    /// Extra CA certificate (PEM) to trust when talking to the provider.
    /// Homelab Kanidm deployments commonly use a private CA.
    pub oidc_ca_cert: Option<PathBuf>,
    /// Skip TLS verification to the provider. Debugging only.
    pub oidc_accept_invalid_certs: bool,
    /// How long a browser session stays valid.
    pub session_ttl_hours: i64,
    /// Set the `Secure` flag on the session cookie. Required for any
    /// non-localhost deployment; turn it off only to test over plain HTTP.
    pub cookie_secure: bool,
    /// SQLite journal mode: "wal", "delete", "truncate", "persist" or
    /// "memory". WAL is much better under concurrency, but it needs shared
    /// memory, which FUSE-backed paths such as Unraid's /mnt/user do not
    /// reliably provide. A failed WAL connection falls back automatically.
    #[serde(deserialize_with = "lenient::string")]
    pub sqlite_journal_mode: String,
    /// Seconds between subscription scheduler ticks.
    pub scheduler_tick_secs: u64,
    /// Auto-update yt-dlp on boot (`yt-dlp -U`).
    pub auto_update_ytdlp: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8080".into(),
            download_dir: PathBuf::from("/data/downloads"),
            video_subdir: "video".into(),
            audio_subdir: "audio".into(),
            data_dir: PathBuf::from("/data/db"),
            ytdlp_path: "yt-dlp".into(),
            ffmpeg_path: None,
            concurrency: 2,
            default_quality: "best".into(),
            default_audio_format: "mp3".into(),
            embed_metadata: true,
            write_subtitles: false,
            subtitle_langs: "en.*".into(),
            output_template: "%(title).200B [%(id)s].%(ext)s".into(),
            cookies_file: None,
            extra_args: Vec::new(),
            rate_limit: None,
            oidc_issuer: None,
            oidc_client_id: None,
            oidc_client_secret: None,
            public_url: None,
            base_path: String::new(),
            oidc_scopes: "openid profile email groups".into(),
            oidc_admin_group: "ytdlr_admins".into(),
            oidc_ca_cert: None,
            oidc_accept_invalid_certs: false,
            session_ttl_hours: 24 * 14,
            cookie_secure: true,
            sqlite_journal_mode: "wal".into(),
            scheduler_tick_secs: 60,
            auto_update_ytdlp: false,
        }
    }
}

impl Config {
    /// Layered load: defaults, then `config.toml` (if present), then
    /// `YTDLR_*` environment variables, which win.
    pub fn load() -> Result<Self> {
        let path = std::env::var("YTDLR_CONFIG").unwrap_or_else(|_| "config.toml".into());
        let cfg: Config = Figment::from(Serialized::defaults(Config::default()))
            .merge(Toml::file(path))
            .merge(Env::prefixed("YTDLR_").split("__"))
            .extract()?;
        Ok(cfg)
    }

    pub fn video_dir(&self) -> PathBuf {
        self.download_dir.join(&self.video_subdir)
    }

    pub fn audio_dir(&self) -> PathBuf {
        self.download_dir.join(&self.audio_subdir)
    }

    /// `base_path` in canonical form: either empty, or a leading slash with
    /// no trailing one. Accepts the sloppy spellings a person is likely to
    /// write in a compose file (`ytdlr`, `/ytdlr/`, `/`).
    pub fn normalized_base_path(&self) -> String {
        normalize_base_path(&self.base_path)
    }

    /// The `Path` attribute for the session cookie. Scoping it to the
    /// sub-path keeps the cookie off every other app on the same domain.
    pub fn cookie_path(&self) -> String {
        let b = self.normalized_base_path();
        if b.is_empty() {
            "/".to_string()
        } else {
            b
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("ytdlr.sqlite")
    }

    /// Validate the OIDC settings up front, so a misconfigured instance fails
    /// at boot with a list of what is missing rather than at the first login.
    pub fn oidc(&self) -> Result<OidcSettings> {
        let mut missing = Vec::new();
        let field =
            |v: &Option<String>, name: &'static str, missing: &mut Vec<&'static str>| match v
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => s.to_string(),
                None => {
                    missing.push(name);
                    String::new()
                }
            };

        let issuer = field(&self.oidc_issuer, "YTDLR_OIDC_ISSUER", &mut missing);
        let client_id = field(&self.oidc_client_id, "YTDLR_OIDC_CLIENT_ID", &mut missing);
        let client_secret = field(
            &self.oidc_client_secret,
            "YTDLR_OIDC_CLIENT_SECRET",
            &mut missing,
        );
        let public_url = field(&self.public_url, "YTDLR_PUBLIC_URL", &mut missing);

        if !missing.is_empty() {
            anyhow::bail!(
                "authentication is not configured; missing {}.\n\
                 ytdlr requires an OIDC provider. With Kanidm:\n    \
                 kanidm system oauth2 create ytdlr ytdlr <PUBLIC_URL>\n    \
                 kanidm system oauth2 add-redirect-url ytdlr <PUBLIC_URL>/auth/callback\n    \
                 kanidm system oauth2 update-scope-map ytdlr <group> openid profile email groups\n    \
                 kanidm system oauth2 show-basic-secret ytdlr",
                missing.join(", ")
            );
        }

        if !self.oidc_scopes.split_whitespace().any(|s| s == "openid") {
            anyhow::bail!(
                "oidc_scopes must include `openid`; Kanidm will not act as an \
                 OIDC provider for a client without it"
            );
        }

        let base = public_url.trim_end_matches('/').to_string();
        let prefix = normalize_base_path(&self.base_path);
        if !prefix.is_empty() && !base.ends_with(&prefix) {
            anyhow::bail!(
                "public_url {base:?} does not end with base_path {prefix:?}. Behind a \
                 reverse proxy at a sub-path both must agree, or the OIDC redirect will \
                 point somewhere the proxy does not route. Expected something like \
                 \"https://example.com{prefix}\"."
            );
        }
        Ok(OidcSettings {
            redirect_url: format!("{base}/auth/callback"),
            public_url: base,
            issuer,
            client_id,
            client_secret,
            scopes: self
                .oidc_scopes
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            admin_group: self.oidc_admin_group.clone(),
            ca_cert: self.oidc_ca_cert.clone(),
            accept_invalid_certs: self.oidc_accept_invalid_certs,
        })
    }
}

pub fn normalize_base_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("/{trimmed}")
    }
}

/// The OIDC settings, once proven complete.
#[derive(Debug, Clone)]
pub struct OidcSettings {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub public_url: String,
    pub redirect_url: String,
    pub scopes: Vec<String>,
    pub admin_group: String,
    pub ca_cert: Option<PathBuf>,
    pub accept_invalid_certs: bool,
}

#[cfg(test)]
// figment::Jail::expect_with returns figment::Error, which is large by its own
// design; nothing here can shrink it.
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;

    /// Figment infers types from environment values, so these all used to
    /// abort startup with "invalid type: found unsigned int".
    #[test]
    fn numeric_looking_env_values_stay_strings() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("YTDLR_DEFAULT_QUALITY", "1080");
            jail.set_env("YTDLR_OIDC_CLIENT_SECRET", "12345678");
            jail.set_env("YTDLR_AUDIO_SUBDIR", "2026");

            let cfg = Config::load().expect("config should load");
            assert_eq!(cfg.default_quality, "1080");
            assert_eq!(cfg.oidc_client_secret.as_deref(), Some("12345678"));
            assert_eq!(cfg.audio_subdir, "2026");
            Ok(())
        });
    }

    #[test]
    fn ordinary_string_values_are_untouched() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("YTDLR_DEFAULT_QUALITY", "best");
            jail.set_env("YTDLR_RATE_LIMIT", "8M");
            jail.set_env("YTDLR_BIND", "0.0.0.0:9000");

            let cfg = Config::load().expect("config should load");
            assert_eq!(cfg.default_quality, "best");
            assert_eq!(cfg.rate_limit.as_deref(), Some("8M"));
            assert_eq!(cfg.bind, "0.0.0.0:9000");
            Ok(())
        });
    }

    #[test]
    fn extra_args_accepts_one_value_or_a_list() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("YTDLR_EXTRA_ARGS", "--no-mtime");
            let cfg = Config::load().expect("single value should load");
            assert_eq!(cfg.extra_args, vec!["--no-mtime".to_string()]);
            Ok(())
        });

        figment::Jail::expect_with(|jail| {
            jail.set_env("YTDLR_EXTRA_ARGS", "--no-mtime, --sleep-requests, 1");
            let cfg = Config::load().expect("comma list should load");
            assert_eq!(cfg.extra_args, vec!["--no-mtime", "--sleep-requests", "1"]);
            Ok(())
        });
    }

    #[test]
    fn typed_settings_still_parse() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("YTDLR_CONCURRENCY", "6");
            jail.set_env("YTDLR_EMBED_METADATA", "false");
            jail.set_env("YTDLR_SCHEDULER_TICK_SECS", "30");

            let cfg = Config::load().expect("config should load");
            assert_eq!(cfg.concurrency, 6);
            assert!(!cfg.embed_metadata);
            assert_eq!(cfg.scheduler_tick_secs, 30);
            Ok(())
        });
    }

    #[test]
    fn a_config_file_is_read_and_env_overrides_it() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                "default_quality = \"720\"\naudio_subdir = \"from-file\"\n",
            )?;
            jail.set_env("YTDLR_DEFAULT_QUALITY", "480");

            let cfg = Config::load().expect("config should load");
            // Numeric-looking value from TOML, and the env value wins.
            assert_eq!(cfg.default_quality, "480");
            assert_eq!(cfg.audio_subdir, "from-file");
            Ok(())
        });
    }

    #[test]
    fn base_paths_are_normalised() {
        let b = |v: &str| normalize_base_path(v);
        assert_eq!(b(""), "");
        assert_eq!(b("/"), "");
        assert_eq!(b("ytdlr"), "/ytdlr");
        assert_eq!(b("/ytdlr"), "/ytdlr");
        assert_eq!(b("/ytdlr/"), "/ytdlr");
        assert_eq!(b("  /ytdlr/  "), "/ytdlr");
        assert_eq!(b("a/b"), "/a/b");
    }

    #[test]
    fn cookie_path_falls_back_to_root() {
        let root = Config::default();
        assert_eq!(root.cookie_path(), "/");

        let sub = Config {
            base_path: "ytdlr".into(),
            ..Config::default()
        };
        assert_eq!(sub.cookie_path(), "/ytdlr");
    }

    #[test]
    fn public_url_must_agree_with_base_path() {
        let mut cfg = Config {
            base_path: "/ytdlr".into(),
            oidc_issuer: Some("https://idm.example.com/oauth2/openid/ytdlr".into()),
            oidc_client_id: Some("ytdlr".into()),
            oidc_client_secret: Some("s".into()),
            ..Config::default()
        };

        // Mismatched: the redirect would land outside what the proxy routes.
        cfg.public_url = Some("https://example.com".into());
        let err = cfg.oidc().unwrap_err().to_string();
        assert!(err.contains("base_path"), "{err}");

        cfg.public_url = Some("https://example.com/ytdlr".into());
        let ok = cfg.oidc().expect("matching prefix should validate");
        assert_eq!(ok.redirect_url, "https://example.com/ytdlr/auth/callback");
    }

    #[test]
    fn derived_paths_are_joined_under_the_root() {
        let cfg = Config {
            download_dir: PathBuf::from("/data/downloads"),
            data_dir: PathBuf::from("/data/db"),
            ..Config::default()
        };
        assert_eq!(cfg.video_dir(), PathBuf::from("/data/downloads/video"));
        assert_eq!(cfg.audio_dir(), PathBuf::from("/data/downloads/audio"));
        assert_eq!(cfg.db_path(), PathBuf::from("/data/db/ytdlr.sqlite"));
    }
}
