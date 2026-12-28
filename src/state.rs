use crate::auth::oidc::Oidc;
use crate::config::Config;
use crate::ytdlp::Ytdlp;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{broadcast, oneshot, Mutex, Notify};

/// Pushed to connected browsers over SSE so the UI does not have to poll.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Progress {
        id: String,
        progress: f64,
        speed: Option<String>,
        eta: Option<String>,
    },
    /// Something changed that warrants refetching the list (status change,
    /// new job, deletion, subscription poll).
    Changed,
}

pub struct AppStateInner {
    pub cfg: Config,
    pub pool: SqlitePool,
    pub ytdlp: Arc<Ytdlp>,
    /// None only when authentication is unconfigured, which `main` refuses to
    /// start with; kept optional so tests can build state without a provider.
    pub oidc: Option<Arc<Oidc>>,
    /// The UI shell with the sub-path prefix substituted in, rendered once at
    /// startup rather than on every page load.
    pub index_html: String,
    /// Wakes the dispatcher when work is enqueued.
    pub wake: Notify,
    pub events: broadcast::Sender<Event>,
    /// Cancellation handles for in-flight jobs. Firing one drops the download
    /// future, and `kill_on_drop` on the Command reaps the yt-dlp process.
    pub running: Mutex<HashMap<String, oneshot::Sender<()>>>,
}

pub type AppState = Arc<AppStateInner>;

impl AppStateInner {
    pub fn with_oidc(cfg: Config, pool: SqlitePool, oidc: Option<Arc<Oidc>>) -> AppState {
        let ytdlp = Arc::new(Ytdlp::new(cfg.clone()));
        let (events, _) = broadcast::channel(512);
        let index_html = crate::INDEX_HTML.replace("__YTDLR_BASE__", &cfg.normalized_base_path());
        Arc::new(Self {
            index_html,
            cfg,
            pool,
            ytdlp,
            oidc,
            wake: Notify::new(),
            events,
            running: Mutex::new(HashMap::new()),
        })
    }

    pub fn emit(&self, ev: Event) {
        // No receivers is the normal case when no browser is open.
        let _ = self.events.send(ev);
    }

    pub fn notify_work(&self) {
        self.wake.notify_one();
    }
}
