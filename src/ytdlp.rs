//! Thin wrapper around the `yt-dlp` binary.
//!
//! Everything goes through the CLI rather than a Rust reimplementation of the
//! extractors: yt-dlp ships extractor fixes constantly and supports well over a
//! thousand sites, so delegating is both less code and far more durable. The
//! trade-off is parsing its output, which is what this module does.

use crate::config::Config;
use crate::models::Kind;
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

/// Prefix markers so we can tell our structured lines apart from yt-dlp's
/// ordinary chatter on the same stream.
const P_MARK: &str = "@@YTDLR_PROGRESS@@";
const F_MARK: &str = "@@YTDLR_FILE@@";

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub percent: f64,
    pub speed: Option<String>,
    pub eta: Option<String>,
}

/// Metadata for a single media item, as returned by `--dump-single-json`.
#[derive(Debug, Clone, Deserialize)]
pub struct MediaInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub extractor_key: Option<String>,
    #[serde(default)]
    pub extractor: Option<String>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    /// Present when the URL was a playlist or channel.
    #[serde(default)]
    pub entries: Option<Vec<PlaylistEntry>>,
    #[serde(default, rename = "_type")]
    pub result_type: Option<String>,
}

impl MediaInfo {
    pub fn best_uploader(&self) -> Option<String> {
        self.uploader.clone().or_else(|| self.channel.clone())
    }
    pub fn best_extractor(&self) -> Option<String> {
        self.extractor_key
            .clone()
            .or_else(|| self.extractor.clone())
    }
    pub fn duration_secs(&self) -> Option<i64> {
        self.duration.map(|d| d.round() as i64)
    }
    pub fn is_playlist(&self) -> bool {
        self.entries.is_some()
            || matches!(
                self.result_type.as_deref(),
                Some("playlist") | Some("multi_video")
            )
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlaylistEntry {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    /// Set for nested (non-flat) results. This is the *containing* page for
    /// some extractors, so `resolved_url` prefers `url` over it.
    #[serde(default)]
    pub webpage_url: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub ie_key: Option<String>,
    /// Live streams that have not started yet, which we want to skip.
    #[serde(default)]
    pub live_status: Option<String>,
}

impl PlaylistEntry {
    /// Work out the URL to re-feed to yt-dlp for this one item.
    ///
    /// In `--flat-playlist` output the entry's own `url` is the item, so it
    /// must be preferred: the generic extractor sets `webpage_url` to the
    /// *containing* page, and trusting that re-downloads the whole playlist
    /// once per entry. Some extractors emit only a bare id plus `ie_key`,
    /// which is why the reconstruction arm below exists.
    pub fn resolved_url(&self) -> Option<String> {
        if let Some(u) = &self.url {
            if is_http_url(u) {
                return Some(u.clone());
            }
        }
        if let Some(u) = &self.webpage_url {
            if is_http_url(u) {
                return Some(u.clone());
            }
        }
        match (self.ie_key.as_deref(), self.id.as_deref()) {
            (Some("Youtube"), Some(id)) => Some(format!("https://www.youtube.com/watch?v={id}")),
            (_, Some(id)) => Some(id.to_string()),
            _ => None,
        }
    }

    pub fn is_upcoming(&self) -> bool {
        matches!(self.live_status.as_deref(), Some("is_upcoming"))
    }
}

/// Translate a UI quality choice into a yt-dlp format selector.
pub fn format_selector(quality: &str) -> String {
    match quality.trim() {
        "" | "best" => "bv*+ba/b".to_string(),
        "worst" => "wv*+wa/w".to_string(),
        "audio" => "ba/b".to_string(),
        q => {
            // Accept "1080", "1080p", or a raw yt-dlp selector.
            let digits: String = q.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() && (q == digits || q == format!("{digits}p")) {
                format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b", h = digits)
            } else {
                q.to_string()
            }
        }
    }
}

pub struct Ytdlp {
    cfg: Config,
}

/// Where a finished download ended up, plus whatever we learned on the way.
#[derive(Debug, Default)]
pub struct DownloadOutcome {
    pub filepath: Option<PathBuf>,
    pub filesize: Option<u64>,
    /// Outputs beyond the first, e.g. sidecar subtitle files.
    pub extra_files: usize,
}

impl Ytdlp {
    pub fn new(cfg: Config) -> Self {
        Self { cfg }
    }

    fn base_cmd(&self) -> Command {
        let mut c = Command::new(&self.cfg.ytdlp_path);
        c.kill_on_drop(true);
        c.arg("--ignore-config");
        c.arg("--no-colors");
        if let Some(ff) = &self.cfg.ffmpeg_path {
            c.arg("--ffmpeg-location").arg(ff);
        }
        if let Some(cookies) = &self.cfg.cookies_file {
            if cookies.exists() {
                c.arg("--cookies").arg(cookies);
            }
        }
        c
    }

    pub async fn version(&self) -> String {
        let out = self
            .base_cmd()
            .arg("--version")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            _ => "unavailable".to_string(),
        }
    }

    pub async fn self_update(&self) -> Result<String> {
        // In a published container the binary is root-owned and the process
        // runs unprivileged, so `-U` cannot possibly succeed. Say that plainly
        // rather than surfacing yt-dlp's oblique failure text.
        if let Some(path) = which_binary(&self.cfg.ytdlp_path) {
            if std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .is_err()
            {
                bail!(
                    "{} is not writable by this process, so yt-dlp cannot update itself. \
                     In Docker, pull a newer image instead (the published image is rebuilt \
                     weekly against the latest yt-dlp).",
                    path.display()
                );
            }
        }

        let out = self
            .base_cmd()
            .arg("-U")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(text.trim().to_string())
    }

    /// Fetch metadata for a single item without downloading.
    pub async fn probe(&self, url: &str) -> Result<MediaInfo> {
        let out = self
            .base_cmd()
            .arg("--dump-single-json")
            .arg("--no-playlist")
            .arg("--no-warnings")
            .arg("--skip-download")
            .arg(url)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .context("spawning yt-dlp for probe")?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("{}", clean_error(&err));
        }
        let info: MediaInfo =
            serde_json::from_slice(&out.stdout).context("parsing yt-dlp metadata JSON")?;
        Ok(info)
    }

    /// Enumerate a channel or playlist cheaply, without resolving each entry.
    pub async fn list_playlist(&self, url: &str, limit: i64) -> Result<MediaInfo> {
        let mut cmd = self.base_cmd();
        cmd.arg("--dump-single-json")
            .arg("--flat-playlist")
            .arg("--no-warnings")
            .arg("--skip-download");
        if limit > 0 {
            cmd.arg("--playlist-end").arg(limit.to_string());
        }
        let out = cmd
            .arg(url)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .context("spawning yt-dlp for playlist listing")?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("{}", clean_error(&err));
        }
        let info: MediaInfo =
            serde_json::from_slice(&out.stdout).context("parsing yt-dlp playlist JSON")?;
        Ok(info)
    }

    /// Run an actual download, reporting progress through `tx` as it goes.
    ///
    /// `dest_dir` is created if needed. Cancellation is handled by the caller
    /// dropping the returned future, which kills the child via `kill_on_drop`.
    pub async fn download(
        &self,
        url: &str,
        kind: Kind,
        quality: Option<&str>,
        audio_format: Option<&str>,
        dest_dir: &Path,
        tx: mpsc::Sender<Progress>,
    ) -> Result<DownloadOutcome> {
        tokio::fs::create_dir_all(dest_dir)
            .await
            .with_context(|| format!("creating {}", dest_dir.display()))?;

        let mut cmd = self.base_cmd();
        cmd.arg("--newline")
            .arg("--no-playlist")
            .arg("--no-warnings")
            .arg("--no-simulate")
            .arg("--progress")
            .arg("--progress-template")
            .arg(format!(
                "{P_MARK}%(progress.downloaded_bytes)s|%(progress.total_bytes)s|\
                 %(progress.total_bytes_estimate)s|%(progress._speed_str)s|%(progress._eta_str)s"
            ))
            // Printed once the file is in its final location, which is what we
            // want to record: the pre-mux temp name is not useful.
            .arg("--print")
            .arg(format!("after_move:{F_MARK}%(filepath)s"))
            .arg("--no-quiet")
            .arg("--paths")
            .arg(dest_dir)
            .arg("--output")
            .arg(&self.cfg.output_template)
            .arg("--no-overwrites")
            .arg("--continue")
            .arg("--retries")
            .arg("10")
            .arg("--fragment-retries")
            .arg("10");

        if let Some(rl) = &self.cfg.rate_limit {
            if !rl.is_empty() {
                cmd.arg("--limit-rate").arg(rl);
            }
        }

        match kind {
            Kind::Audio => {
                let fmt = audio_format.unwrap_or(&self.cfg.default_audio_format);
                cmd.arg("-f")
                    .arg("ba/b")
                    .arg("--extract-audio")
                    .arg("--audio-format")
                    .arg(fmt)
                    .arg("--audio-quality")
                    .arg("0");
                if self.cfg.embed_metadata {
                    cmd.arg("--embed-metadata").arg("--embed-thumbnail");
                }
            }
            Kind::Video => {
                let q = quality.unwrap_or(&self.cfg.default_quality);
                cmd.arg("-f")
                    .arg(format_selector(q))
                    .arg("--merge-output-format")
                    .arg("mp4");
                if self.cfg.embed_metadata {
                    cmd.arg("--embed-metadata").arg("--embed-thumbnail");
                }
                if self.cfg.write_subtitles {
                    cmd.arg("--write-subs")
                        .arg("--write-auto-subs")
                        .arg("--sub-langs")
                        .arg(&self.cfg.subtitle_langs)
                        .arg("--convert-subs")
                        .arg("srt");
                }
            }
        }

        for extra in &self.cfg.extra_args {
            cmd.arg(extra);
        }
        cmd.arg(url);

        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawning {}", self.cfg.ytdlp_path))?;

        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;

        let mut outcome = DownloadOutcome::default();
        let mut stderr_tail: Vec<String> = Vec::new();

        let mut out_lines = BufReader::new(stdout).lines();
        let mut err_lines = BufReader::new(stderr).lines();

        // yt-dlp splits progress and diagnostics across both streams depending
        // on version and whether stdout is a tty, so watch both.
        loop {
            tokio::select! {
                line = out_lines.next_line() => match line? {
                    Some(l) => handle_line(&l, &tx, &mut outcome).await,
                    None => break,
                },
                line = err_lines.next_line() => match line? {
                    Some(l) => {
                        handle_line(&l, &tx, &mut outcome).await;
                        if !l.trim().is_empty() && !l.contains(P_MARK) {
                            stderr_tail.push(l);
                            if stderr_tail.len() > 40 {
                                stderr_tail.remove(0);
                            }
                        }
                    }
                    None => break,
                },
            }
        }

        // Drain whatever is left on the stream that did not hit EOF first.
        while let Some(l) = out_lines.next_line().await? {
            handle_line(&l, &tx, &mut outcome).await;
        }
        while let Some(l) = err_lines.next_line().await? {
            handle_line(&l, &tx, &mut outcome).await;
            if !l.trim().is_empty() && !l.contains(P_MARK) {
                stderr_tail.push(l);
                if stderr_tail.len() > 40 {
                    stderr_tail.remove(0);
                }
            }
        }

        let status = child.wait().await?;
        if !status.success() {
            let joined = stderr_tail.join("\n");
            bail!(
                "yt-dlp exited with {}: {}",
                status.code().unwrap_or(-1),
                clean_error(&joined)
            );
        }

        // `--no-overwrites` skips an existing file and prints nothing to
        // after_move, so fall back to asking yt-dlp where it would have put it.
        if outcome.filepath.is_none() {
            if let Ok(p) = self
                .predict_filename(url, kind, quality, audio_format, dest_dir)
                .await
            {
                if p.exists() {
                    outcome.filepath = Some(p);
                }
            }
        }

        if let Some(p) = &outcome.filepath {
            if let Ok(md) = tokio::fs::metadata(p).await {
                outcome.filesize = Some(md.len());
            }
        }

        Ok(outcome)
    }

    async fn predict_filename(
        &self,
        url: &str,
        kind: Kind,
        quality: Option<&str>,
        audio_format: Option<&str>,
        dest_dir: &Path,
    ) -> Result<PathBuf> {
        let mut cmd = self.base_cmd();
        cmd.arg("--no-playlist")
            .arg("--no-warnings")
            .arg("--print")
            .arg("filename")
            .arg("--paths")
            .arg(dest_dir)
            .arg("--output")
            .arg(&self.cfg.output_template);
        match kind {
            Kind::Audio => {
                cmd.arg("-f")
                    .arg("ba/b")
                    .arg("--extract-audio")
                    .arg("--audio-format")
                    .arg(audio_format.unwrap_or(&self.cfg.default_audio_format));
            }
            Kind::Video => {
                cmd.arg("-f")
                    .arg(format_selector(
                        quality.unwrap_or(&self.cfg.default_quality),
                    ))
                    .arg("--merge-output-format")
                    .arg("mp4");
            }
        }
        let out = cmd
            .arg(url)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .await?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            bail!("could not predict filename");
        }
        Ok(PathBuf::from(s))
    }
}

async fn handle_line(line: &str, tx: &mpsc::Sender<Progress>, outcome: &mut DownloadOutcome) {
    if let Some(idx) = line.find(P_MARK) {
        let payload = &line[idx + P_MARK.len()..];
        if let Some(p) = parse_progress(payload) {
            // A full queue just means the UI is behind; dropping a frame is fine.
            let _ = tx.try_send(p);
        }
        return;
    }
    if let Some(idx) = line.find(F_MARK) {
        let path = line[idx + F_MARK.len()..].trim();
        if !path.is_empty() {
            if outcome.filepath.is_none() {
                outcome.filepath = Some(PathBuf::from(path));
            } else {
                outcome.extra_files += 1;
                tracing::debug!(target: "ytdlp", "additional output file: {}", path);
            }
        }
        return;
    }
    if !line.trim().is_empty() {
        tracing::debug!(target: "ytdlp", "{}", line.trim_end());
    }
}

/// Resolve a configured binary name to a path, searching PATH for a bare name.
fn which_binary(cmd: &str) -> Option<PathBuf> {
    let p = Path::new(cmd);
    if p.is_absolute() || cmd.contains('/') {
        return p.exists().then(|| p.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(cmd))
            .find(|c| c.is_file())
    })
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

fn parse_progress(s: &str) -> Option<Progress> {
    let parts: Vec<&str> = s.trim().split('|').collect();
    if parts.len() < 5 {
        return None;
    }
    let num = |v: &str| -> Option<f64> {
        let v = v.trim();
        if v.is_empty() || v == "NA" || v == "None" {
            None
        } else {
            v.parse::<f64>().ok()
        }
    };
    let txt = |v: &str| -> Option<String> {
        let v = v.trim();
        if v.is_empty() || v == "NA" || v == "None" {
            None
        } else {
            Some(v.to_string())
        }
    };

    let downloaded = num(parts[0])?;
    let total = num(parts[1]).or_else(|| num(parts[2]));
    let percent = match total {
        Some(t) if t > 0.0 => (downloaded / t * 100.0).clamp(0.0, 100.0),
        _ => return None,
    };

    Some(Progress {
        percent,
        speed: txt(parts[3]),
        eta: txt(parts[4]),
    })
}

/// yt-dlp errors are verbose and repeat the "ERROR:" prefix; keep the useful part.
fn clean_error(raw: &str) -> String {
    let mut best: Option<String> = None;
    for line in raw.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if l.starts_with("ERROR:") {
            best = Some(l.trim_start_matches("ERROR:").trim().to_string());
        }
    }
    let msg = best.unwrap_or_else(|| {
        raw.lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("unknown yt-dlp failure")
            .trim()
            .to_string()
    });
    let msg = msg.trim();
    if msg.len() > 500 {
        format!("{}…", &msg[..500])
    } else {
        msg.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_presets() {
        assert_eq!(format_selector("best"), "bv*+ba/b");
        assert_eq!(format_selector(""), "bv*+ba/b");
        assert_eq!(
            format_selector("1080"),
            "bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b"
        );
        assert_eq!(
            format_selector("720p"),
            "bv*[height<=720]+ba/b[height<=720]/bv*+ba/b"
        );
        // A raw selector passes through untouched.
        assert_eq!(
            format_selector("bv[vcodec^=av01]+ba"),
            "bv[vcodec^=av01]+ba"
        );
    }

    #[test]
    fn progress_parsing() {
        let p = parse_progress("5242880|10485760|NA|1.20MiB/s|00:04").unwrap();
        assert!((p.percent - 50.0).abs() < 0.01);
        assert_eq!(p.speed.as_deref(), Some("1.20MiB/s"));
        assert_eq!(p.eta.as_deref(), Some("00:04"));

        // Falls back to the estimate when total is unknown.
        let p = parse_progress("100|NA|400|NA|NA").unwrap();
        assert!((p.percent - 25.0).abs() < 0.01);
        assert!(p.speed.is_none());

        // No usable total at all.
        assert!(parse_progress("100|NA|NA|NA|NA").is_none());
        assert!(parse_progress("garbage").is_none());
    }

    #[test]
    fn which_resolves_absolute_and_path_lookups() {
        // An absolute path that does not exist resolves to nothing.
        assert!(which_binary("/definitely/not/here/yt-dlp").is_none());
        // A bare name present on PATH in every environment this runs in.
        assert!(which_binary("sh").is_some());
        assert!(which_binary("almost-certainly-not-a-real-binary-xyz").is_none());
    }

    #[test]
    fn error_cleaning() {
        let raw = "WARNING: something\nERROR: [youtube] abc: Video unavailable\n";
        assert_eq!(clean_error(raw), "[youtube] abc: Video unavailable");
        assert_eq!(clean_error("plain failure"), "plain failure");
    }

    fn entry() -> PlaylistEntry {
        PlaylistEntry {
            id: None,
            title: None,
            url: None,
            webpage_url: None,
            duration: None,
            thumbnail: None,
            ie_key: None,
            live_status: None,
        }
    }

    #[test]
    fn entry_url_prefers_the_item_over_the_containing_page() {
        // The generic extractor reports the parent page in webpage_url while
        // `url` holds the actual item; preferring webpage_url here would make
        // every entry re-download the whole playlist.
        let mut e = entry();
        e.url = Some("http://host/Episode%201.mp4".into());
        e.webpage_url = Some("http://host/channel.html".into());
        assert_eq!(e.resolved_url().unwrap(), "http://host/Episode%201.mp4");
    }

    #[test]
    fn entry_url_falls_back_to_webpage_url() {
        let mut e = entry();
        e.webpage_url = Some("https://host/watch/42".into());
        assert_eq!(e.resolved_url().unwrap(), "https://host/watch/42");

        // A non-absolute `url` must not win over a usable webpage_url.
        let mut e2 = entry();
        e2.url = Some("42".into());
        e2.webpage_url = Some("https://host/watch/42".into());
        assert_eq!(e2.resolved_url().unwrap(), "https://host/watch/42");
    }

    #[test]
    fn entry_url_reconstruction() {
        let mut e = entry();
        e.id = Some("abc123XYZ".into());
        e.ie_key = Some("Youtube".into());
        assert_eq!(
            e.resolved_url().unwrap(),
            "https://www.youtube.com/watch?v=abc123XYZ"
        );

        // Nothing usable at all.
        assert!(entry().resolved_url().is_none());
    }
}
