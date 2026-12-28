use serde::{Deserialize, Serialize};
use sqlx::FromRow;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Video,
    Audio,
}

impl Kind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Video => "video",
            Kind::Audio => "audio",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "audio" => Kind::Audio,
            _ => Kind::Video,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Download {
    pub id: String,
    pub url: String,
    pub kind: String,
    pub status: String,
    pub title: Option<String>,
    pub uploader: Option<String>,
    pub extractor: Option<String>,
    pub thumbnail: Option<String>,
    pub duration: Option<i64>,
    pub filepath: Option<String>,
    pub filesize: Option<i64>,
    pub quality: Option<String>,
    pub audio_format: Option<String>,
    pub progress: f64,
    pub speed: Option<String>,
    pub eta: Option<String>,
    pub error: Option<String>,
    pub subscription_id: Option<String>,
    pub video_id: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Subscription {
    pub id: String,
    pub url: String,
    pub name: String,
    pub kind: String,
    pub quality: Option<String>,
    pub audio_format: Option<String>,
    pub enabled: i64,
    pub interval_mins: i64,
    pub fetch_limit: i64,
    pub backfill: i64,
    pub folder: Option<String>,
    pub last_polled: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub user_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct NewDownload {
    pub url: String,
    #[serde(default)]
    pub kind: Kind,
    pub quality: Option<String>,
    pub audio_format: Option<String>,
    /// Treat the URL as a playlist/channel and enqueue every entry.
    #[serde(default)]
    pub playlist: bool,
    /// Cap on entries when `playlist` is set. 0 = all.
    #[serde(default)]
    pub playlist_limit: i64,
}

#[derive(Debug, Deserialize)]
pub struct NewSubscription {
    pub url: String,
    pub name: Option<String>,
    #[serde(default)]
    pub kind: Kind,
    pub quality: Option<String>,
    pub audio_format: Option<String>,
    pub interval_mins: Option<i64>,
    pub fetch_limit: Option<i64>,
    #[serde(default)]
    pub backfill: bool,
    pub folder: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateSubscription {
    pub name: Option<String>,
    pub kind: Option<Kind>,
    pub quality: Option<String>,
    pub audio_format: Option<String>,
    pub enabled: Option<bool>,
    pub interval_mins: Option<i64>,
    pub fetch_limit: Option<i64>,
    pub folder: Option<String>,
}

/// A media file discovered on disk under the download root.
#[derive(Debug, Serialize)]
pub struct LibraryFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified: Option<String>,
    pub kind: String,
    /// Who downloaded it, where known. None marks a file with no owning row,
    /// which only admins are shown.
    pub owner: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub queued: i64,
    pub running: i64,
    pub done: i64,
    pub error: i64,
    pub subscriptions: i64,
    pub ytdlp_version: String,
}
