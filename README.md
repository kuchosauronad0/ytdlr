# ytdlr

A self-hosted media downloader with a web UI, written in Rust and shipped as a
single container. Paste a URL to grab a video or just its audio, or subscribe to
a channel and let it pull new uploads on a schedule.

It drives [yt-dlp](https://github.com/yt-dlp/yt-dlp) as a subprocess rather than
reimplementing extractors, so **every site yt-dlp supports works** — well over a
thousand of them, not just YouTube — and site fixes arrive by updating yt-dlp
instead of rebuilding this.

## Features

- **Video or audio-only** per download, with a quality cap (best → 360p) or an
  audio codec (mp3, m4a, opus, flac, wav, vorbis).
- **Channel and playlist subscriptions** polled on a per-subscription interval;
  new uploads are queued automatically. Optional back-catalogue backfill, or
  start from the next upload.
- **Playlist fan-out**: a playlist URL becomes one job per item, each with its
  own progress, error and retry.
- **Live progress** over server-sent events — no polling, no page refresh.
- **Built-in library browser** with in-browser playback (HTTP range requests, so
  seeking works) and download links.
- **Durable queue**: jobs live in SQLite, bounded concurrency, and anything
  interrupted by a restart is automatically requeued.
- Optional **API key** (Bearer, `X-Api-Key`, or HTTP basic).
- Single static binary, ~8 MB; the UI is compiled into it.

## Deploying from GitHub (the intended path)

The image is built by GitHub Actions and published to GitHub Container
Registry. Your server pulls it; nothing is compiled on the server.

### One-time setup

1. Create a repository and push this tree:

   ```bash
   git init && git add . && git commit -m "ytdlr"
   git branch -M main
   git remote add origin git@github.com:OWNER/ytdlr.git
   git push -u origin main
   ```

2. The `build` workflow runs on that push. It tests, then builds
   `linux/amd64` and `linux/arm64` and pushes to
   `ghcr.io/OWNER/ytdlr:latest`. No secrets to configure — it uses the
   automatic `GITHUB_TOKEN`.

   If the push is rejected with a permissions error, enable
   **Settings → Actions → General → Workflow permissions → Read and write**.

3. Decide whether the package is public. By default a new GHCR package
   inherits private visibility, which means your server has to log in.
   Either:
   - make it public: **Packages → ytdlr → Package settings → Change
     visibility → Public**, and then nothing on the server needs credentials; or
   - keep it private and run once on the server:
     ```bash
     docker login ghcr.io -u OWNER -p <PAT with read:packages>
     ```

### Unraid

Edit `docker-compose.yml`, replace `OWNER` with your GitHub username
(lowercase), then create the folders:

```bash
mkdir -p /mnt/user/appdata/ytdlr /mnt/user/media/ytdlr
chown -R 99:100 /mnt/user/appdata/ytdlr /mnt/user/media/ytdlr
```

Add the stack through the **Compose Manager** plugin (paste the file), or from
a terminal:

```bash
docker compose up -d
```

Then open `http://<tower>:8080`.

That compose file is the only one you need on the server. It pulls a prebuilt
image, runs as `99:100` so files land owned by `nobody:users`, keeps media in
`/mnt/user/media/ytdlr` and the database in `/mnt/user/appdata/ytdlr`, and sets
the labels that make Unraid's **WebUI** button and icon work.

### Updating

```bash
docker compose pull && docker compose up -d
```

CI rebuilds the image every Monday against the newest yt-dlp, so pulling is how
you pick up extractor fixes when a site changes. The **Update yt-dlp** button in
the UI cannot write to a container image and will say so plainly instead of
failing obscurely.

### Building locally instead

`docker-compose.dev.yml` builds from the checkout rather than pulling:

```bash
docker compose -f docker-compose.dev.yml up -d --build
```

### From source, no container

Needs Rust 1.82+, plus `yt-dlp` and `ffmpeg` on `PATH`.

```bash
cargo build --release
cp config.example.toml config.toml   # edit paths
./target/release/ytdlr
```

## Configuration

Every setting can come from `config.toml` or from a `YTDLR_`-prefixed
environment variable; the environment wins. See `config.example.toml` for the
annotated list. The ones worth knowing:

| Variable | Default | Notes |
|---|---|---|
| `YTDLR_BIND` | `0.0.0.0:8080` | Listen address. |
| `YTDLR_DOWNLOAD_DIR` | `/data/downloads` | Root for media. |
| `YTDLR_CONCURRENCY` | `2` | Simultaneous downloads. |
| `YTDLR_DEFAULT_QUALITY` | `best` | `best`, `worst`, a height like `1080`, or a raw yt-dlp selector. |
| `YTDLR_DEFAULT_AUDIO_FORMAT` | `mp3` | Codec for audio-only jobs. |
| `YTDLR_OUTPUT_TEMPLATE` | `%(title).200B [%(id)s].%(ext)s` | yt-dlp output template. |
| `YTDLR_WRITE_SUBTITLES` | `false` | Write `.srt` sidecars for video. |
| `YTDLR_COOKIES_FILE` | unset | Netscape cookie jar for gated media. |
| `YTDLR_RATE_LIMIT` | unset | e.g. `4M`. |
| `YTDLR_API_KEY` | unset | When set, every request needs it. |
| `YTDLR_EXTRA_ARGS` | `[]` | Raw args appended to every yt-dlp call. |

### Authentication

With no `api_key` the server is wide open to anything that can reach the port,
and it logs a warning saying so. Behind a reverse proxy on a private network
that is often what you want; exposed to the internet it is not. Set
`YTDLR_API_KEY` and the UI will prompt for it once per browser tab.

It is a single shared secret, not user accounts. For anything more, put it
behind an authenticating proxy.

## HTTP API

All endpoints are JSON. `POST /api/downloads` is the one most worth scripting.

```bash
# Queue a video
curl -X POST localhost:8080/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com/watch/123","kind":"video","quality":"1080"}'

# Audio only
curl -X POST localhost:8080/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com/watch/123","kind":"audio","audio_format":"opus"}'

# Fan a playlist out into one job per item
curl -X POST localhost:8080/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com/playlist/xyz","playlist":true,"playlist_limit":50}'

# Subscribe to a channel
curl -X POST localhost:8080/api/subscriptions \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com/@someone","kind":"audio","interval_mins":360}'
```

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/stats` | Counts and yt-dlp version. |
| `GET` | `/api/probe?url=` | Metadata preview without downloading. |
| `GET` | `/api/downloads` | List; `?status=`, `?limit=`, `?subscription_id=`. |
| `POST` | `/api/downloads` | Queue one item or a whole playlist. |
| `POST` | `/api/downloads/:id/retry` | Requeue. |
| `POST` | `/api/downloads/:id/cancel` | Kill a running job or drop a queued one. |
| `DELETE` | `/api/downloads/:id?delete_file=` | Remove the row, optionally the file. |
| `POST` | `/api/downloads/clear?status=` | Purge history rows; files are kept. |
| `GET`/`POST` | `/api/subscriptions` | List / create. |
| `PATCH`/`DELETE` | `/api/subscriptions/:id` | Edit / unsubscribe. |
| `POST` | `/api/subscriptions/:id/poll` | Poll immediately. |
| `GET` | `/api/library?kind=&search=` | Media files found on disk. |
| `GET` | `/api/events` | SSE progress stream. |
| `POST` | `/api/ytdlp/update` | Run `yt-dlp -U`. |
| `GET`/`DELETE` | `/media/<path>` | Stream (range-capable) or delete a file. |
| `GET` | `/healthz` | Health check. |

## How it works

```
browser ──HTTP/SSE──> axum ──> SQLite queue
                        │          ▲
                        │          │ claim (UPDATE…RETURNING)
                        ├─> worker pool ──spawn──> yt-dlp ──> ffmpeg
                        └─> scheduler ──poll──> yt-dlp --flat-playlist
```

A few decisions worth flagging:

- **Jobs are claimed with a single `UPDATE … RETURNING`**, so two workers can
  never take the same row, and a crash mid-download leaves a row that is
  requeued on the next boot rather than lost.
- **Subscription items are recorded as seen *before* the download runs.** A
  failure therefore surfaces in the UI as a retryable error instead of being
  re-enqueued on every poll, which would hammer the source.
- **Progress is parsed from `--progress-template`** and written at most once
  per ~700 ms, so a fast download does not turn into hundreds of writes.
- **Paths are stored relative to the download root**, so the volume can move.
  Client-supplied paths are component-checked and then re-checked after symlink
  resolution before anything is served or deleted.
- **A first poll with backfill off seeds the seen-list without downloading**, so
  subscribing to a channel with a decade of uploads does not start a decade of
  downloads.

## Notes and limits

- The image takes the newest yt-dlp at build time (`YTDLP_VERSION=latest`),
  and CI rebuilds weekly. To pin a specific release instead, pass
  `--build-arg YTDLP_VERSION=2025.11.12`.
- File ownership is a runtime concern, not a build one: the image bakes in no
  uid, so set `user: "99:100"` (or whatever owns your shares) in compose. There
  are no `PUID`/`PGID` build arguments.
- The arm64 image is cross-compiled from the amd64 runner rather than emulated,
  which is why the build takes minutes rather than most of an hour.
- `concurrency` is downloads, not threads. Each one may spawn ffmpeg, so 2–4 is
  sensible on a small box.
- Live streams still in progress are skipped by subscriptions (`is_upcoming`),
  but a currently-live stream will be captured and will run until it ends.
- The library view lists what is on disk, which may include files this instance
  did not download.
- Only you are responsible for respecting the terms of service of the sites you
  point it at, and the copyright of what you download.

## Repository layout

| Path | What it is |
|---|---|
| `docker-compose.yml` | The deployment file: pulls from GHCR, Unraid-ready. |
| `docker-compose.dev.yml` | Builds from source instead, for hacking on it. |
| `.github/workflows/docker.yml` | Test, then multi-arch build and push to GHCR. |
| `Dockerfile` | Cross-compiling two-stage build. |
| `config.example.toml` | Every setting, annotated. |
| `src/` | The service. `ytdlp.rs` is the subprocess wrapper, `worker.rs` the queue, `scheduler.rs` the subscription poller. |
| `static/` | UI, compiled into the binary. |

## Licence

MIT.
