# syntax=docker/dockerfile:1

# ─────────────────────────── build ───────────────────────────
# Pinned to the build platform on purpose: the Rust compile is cross-compiled
# to the target rather than emulated, which turns a ~25 minute QEMU arm64
# build into a couple of minutes.
FROM --platform=${BUILDPLATFORM} rust:1.97-bookworm AS builder

ARG TARGETARCH
ARG YTDLP_VERSION=latest

WORKDIR /build

# Cross toolchain for the target. amd64 needs nothing extra.
RUN set -eux; \
    case "${TARGETARCH}" in \
      amd64) RUST_TARGET=x86_64-unknown-linux-gnu ;; \
      arm64) RUST_TARGET=aarch64-unknown-linux-gnu; \
             apt-get update; \
             apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; \
             rm -rf /var/lib/apt/lists/* ;; \
      *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    rustup target add "${RUST_TARGET}"; \
    echo "${RUST_TARGET}" > /rust-target

ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc

# Dependencies on their own layer so source edits do not rebuild the world.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked --target "$(cat /rust-target)" \
    && rm -rf src

COPY migrations ./migrations
COPY static ./static
COPY src ./src

RUN set -eux; \
    touch src/main.rs; \
    RUST_TARGET="$(cat /rust-target)"; \
    cargo build --release --locked --target "${RUST_TARGET}"; \
    cp "target/${RUST_TARGET}/release/ytdlr" /ytdlr; \
    case "${TARGETARCH}" in \
      arm64) aarch64-linux-gnu-strip /ytdlr ;; \
      *) strip /ytdlr ;; \
    esac

# Fetched here, on the native platform, so the runtime stage never has to
# execute a foreign binary just to install one.
RUN set -eux; \
    case "${TARGETARCH}" in \
      amd64) ASSET=yt-dlp_linux ;; \
      arm64) ASSET=yt-dlp_linux_aarch64 ;; \
    esac; \
    if [ "${YTDLP_VERSION}" = "latest" ]; then \
      URL="https://github.com/yt-dlp/yt-dlp/releases/latest/download/${ASSET}"; \
    else \
      URL="https://github.com/yt-dlp/yt-dlp/releases/download/${YTDLP_VERSION}/${ASSET}"; \
    fi; \
    curl -fsSL --retry 3 -o /yt-dlp "${URL}"; \
    chmod 0755 /yt-dlp

# ────────────────────────── runtime ──────────────────────────
FROM debian:bookworm-slim AS runtime

LABEL org.opencontainers.image.title="ytdlr" \
      org.opencontainers.image.description="Self-hosted media downloader with channel subscriptions" \
      org.opencontainers.image.source="https://github.com/OWNER/ytdlr" \
      org.opencontainers.image.licenses="MIT"

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        ffmpeg \
        curl \
        tini \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /yt-dlp /usr/local/bin/yt-dlp
COPY --from=builder /ytdlr  /usr/local/bin/ytdlr

# A default non-root identity for a plain `docker run`. The image does NOT
# bake the uid into anything that matters: run it with `user: "99:100"` (or
# any other uid:gid) and everything still works, because the only paths
# written to are the mounted ones under /data.
RUN groupadd -g 1000 ytdlr \
    && useradd -u 1000 -g 1000 -M -s /usr/sbin/nologin ytdlr \
    && mkdir -p /data/downloads /data/db \
    && chown -R 1000:1000 /data

# HOME and the cache live inside the mounted appdata volume, so an arbitrary
# runtime uid always has somewhere writable. Without this, yt-dlp fails to
# cache (notably YouTube's signature cache) whenever uid has no home.
ENV HOME=/data/db \
    XDG_CACHE_HOME=/data/db/cache \
    YTDLR_BIND=0.0.0.0:8080 \
    YTDLR_DOWNLOAD_DIR=/data/downloads \
    YTDLR_DATA_DIR=/data/db \
    YTDLR_YTDLP_PATH=/usr/local/bin/yt-dlp \
    YTDLR_FFMPEG_PATH=/usr/bin/ffmpeg \
    YTDLR_CONCURRENCY=2 \
    YTDLR_LOG=info

VOLUME ["/data/downloads", "/data/db"]
EXPOSE 8080
USER 1000:1000
WORKDIR /data

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1

# tini reaps yt-dlp/ffmpeg children, so cancelled downloads leave no zombies.
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["/usr/local/bin/ytdlr"]
