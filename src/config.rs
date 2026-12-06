use anyhow::Result;
use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Address to bind the HTTP server to.
    pub bind: String,
    /// Root directory for finished media.
    pub download_dir: PathBuf,
    /// Subdirectory under `download_dir` for video downloads.
    pub video_subdir: String,
    /// Subdirectory under `download_dir` for audio-only downloads.
    pub audio_subdir: String,
    /// Where the SQLite database lives.
    pub data_dir: PathBuf,
    /// Path to the yt-dlp binary.
    pub ytdlp_path: String,
    /// Path to ffmpeg, handed to yt-dlp for muxing/extraction.
    pub ffmpeg_path: Option<String>,
    /// How many downloads may run at once.
    pub concurrency: usize,
    /// Default video format selector.
    pub default_quality: String,
    /// Default audio codec for audio-only downloads.
    pub default_audio_format: String,
    /// Embed metadata and thumbnails into output files.
    pub embed_metadata: bool,
    /// Write .srt subtitles alongside video downloads.
    pub write_subtitles: bool,
    /// Subtitle languages to request when `write_subtitles` is on.
    pub subtitle_langs: String,
    /// Output filename template (yt-dlp syntax).
    pub output_template: String,
    /// Optional cookies.txt passed to yt-dlp for age/region-gated media.
    pub cookies_file: Option<PathBuf>,
    /// Extra raw arguments appended to every yt-dlp invocation.
    pub extra_args: Vec<String>,
    /// Rate limit handed to yt-dlp, e.g. "2M". Empty = unlimited.
    pub rate_limit: Option<String>,
    /// When set, every request must present this as a Bearer token,
    /// an `X-Api-Key` header, or HTTP basic auth password.
    pub api_key: Option<String>,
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
            api_key: None,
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

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("ytdlr.sqlite")
    }
}
