#!/usr/bin/env bash
#
# Install ytdlr on example.com and publish it under https://<domain>/ytdlr.
#
# Idempotent: safe to re-run to update the image or change settings. Existing
# data and an existing client secret are preserved unless explicitly replaced.
#
#   sudo YTDLR_IMAGE=ghcr.io/you/ytdlr:latest \
#        YTDLR_OIDC_CLIENT_SECRET='...' \
#        ./install-ytdlr.sh
#
# Run with --no-start to write the configuration and nginx snippet without
# pulling or starting anything, so it can be reviewed first.

set -euo pipefail

# ─────────────────────────── settings ───────────────────────────
# Every one of these can be overridden from the environment.

INSTALL_DIR="${INSTALL_DIR:-/opt/ytdlr}"
MEDIA_DIR="${MEDIA_DIR:-${INSTALL_DIR}/media}"
DB_DIR="${DB_DIR:-${INSTALL_DIR}/db}"
SERVICE_USER="${SERVICE_USER:-ytdlr}"

YTDLR_IMAGE="${YTDLR_IMAGE:-}"

# Loopback only: nginx is the sole way in, so firewalld needs no change.
BIND_ADDRESS="${BIND_ADDRESS:-127.0.0.1}"
HOST_PORT="${HOST_PORT:-8089}"

DOMAIN="${DOMAIN:-example.com}"
BASE_PATH="${BASE_PATH:-/ytdlr}"
PUBLIC_URL="${PUBLIC_URL:-https://${DOMAIN}${BASE_PATH}}"

NGINX_SNIPPET_DIR="${NGINX_SNIPPET_DIR:-/etc/nginx/conf.d/${DOMAIN}.d}"
# Optional. When set, the include line is added to this vhost automatically;
# otherwise the script tells you the one line to add yourself.
VHOST_FILE="${VHOST_FILE:-}"

OIDC_ISSUER="${YTDLR_OIDC_ISSUER:-https://idm.${DOMAIN}/oauth2/openid/ytdlr}"
OIDC_CLIENT_ID="${YTDLR_OIDC_CLIENT_ID:-ytdlr}"
OIDC_CLIENT_SECRET="${YTDLR_OIDC_CLIENT_SECRET:-}"
OIDC_ADMIN_GROUP="${YTDLR_OIDC_ADMIN_GROUP:-ytdlr_admins}"

CONCURRENCY="${YTDLR_CONCURRENCY:-2}"
DEFAULT_QUALITY="${YTDLR_DEFAULT_QUALITY:-1080}"
DEFAULT_AUDIO_FORMAT="${YTDLR_DEFAULT_AUDIO_FORMAT:-mp3}"
SCHEDULER_TICK_SECS="${YTDLR_SCHEDULER_TICK_SECS:-60}"
RATE_LIMIT="${YTDLR_RATE_LIMIT:-}"
MEMORY_LIMIT="${MEMORY_LIMIT:-1536M}"
LOG_LEVEL="${YTDLR_LOG:-info}"

# Optional: a Netscape cookies.txt for members-only or age-gated content.
COOKIES_SRC="${COOKIES_SRC:-}"

# Optional: only needed if the GHCR package is private.
REGISTRY_USER="${REGISTRY_USER:-}"
REGISTRY_TOKEN="${REGISTRY_TOKEN:-}"

NO_START=0
[[ "${1:-}" == "--no-start" ]] && NO_START=1
if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
    cat <<'USAGE'
install-ytdlr.sh — install ytdlr and publish it under https://<domain>/ytdlr

  sudo YTDLR_IMAGE=ghcr.io/you/ytdlr:latest \
       YTDLR_OIDC_CLIENT_SECRET='...' \
       ./install-ytdlr.sh [--no-start]

Idempotent: re-run it to update the image or change settings. Data and the
installed client secret are preserved. --no-start writes the configuration
and nginx snippet without pulling or starting anything.

SETTINGS (environment, with defaults)
  INSTALL_DIR=/opt/ytdlr          MEDIA_DIR=${INSTALL_DIR}/media
  DB_DIR=${INSTALL_DIR}/db        SERVICE_USER=ytdlr
  DOMAIN=example.com          BASE_PATH=/ytdlr
  PUBLIC_URL=https://${DOMAIN}${BASE_PATH}
  BIND_ADDRESS=127.0.0.1          HOST_PORT=8089
  NGINX_SNIPPET_DIR=/etc/nginx/conf.d/${DOMAIN}.d
  VHOST_FILE=                     (set to have the include line added for you)
  YTDLR_OIDC_ISSUER=https://idm.${DOMAIN}/oauth2/openid/ytdlr
  YTDLR_OIDC_CLIENT_ID=ytdlr      YTDLR_OIDC_ADMIN_GROUP=ytdlr_admins
  YTDLR_CONCURRENCY=2             YTDLR_DEFAULT_QUALITY=1080
  COOKIES_SRC=                    (Netscape cookies.txt for members-only video)
  REGISTRY_USER= REGISTRY_TOKEN=  (only if the GHCR package is private)

KANIDM SETUP, BEFORE THE FIRST RUN
OAuth2 clients are managed by idm_admin, not admin:

  KAN="docker run --rm -it -v kanidm-config:/root/.config kanidm/tools:latest kanidm"
  ${KAN} login --name idm_admin

  ${KAN} system oauth2 create ytdlr "ytdlr" https://example.com/ytdlr --name idm_admin
  ${KAN} system oauth2 add-redirect-url ytdlr \
      https://example.com/ytdlr/auth/callback --name idm_admin

  ${KAN} group create ytdlr_users  --name idm_admin
  ${KAN} group create ytdlr_admins --name idm_admin
  ${KAN} group add-members ytdlr_users  <you> --name idm_admin
  ${KAN} group add-members ytdlr_admins <you> --name idm_admin

  # openid is mandatory; groups carries the admin mapping.
  ${KAN} system oauth2 update-scope-map ytdlr ytdlr_users \
      openid profile email groups --name idm_admin
  ${KAN} system oauth2 update-scope-map ytdlr ytdlr_admins \
      openid profile email groups --name idm_admin

  ${KAN} system oauth2 prefer-short-username ytdlr --name idm_admin
  ${KAN} system oauth2 show-basic-secret ytdlr --name idm_admin

Do NOT enable set-legacy-crypto for this client: ytdlr expects Kanidm's
default ES256 and rejects RS256.

NGINX
The script writes a location snippet but will not edit a server block that
already serves other sites. Add this once, inside the TLS server block for
your domain (or pass VHOST_FILE= to have it inserted):

    include /etc/nginx/conf.d/<domain>.d/*.conf;

The script checks the running config afterwards and tells you if it is
missing. If its own snippet ever makes nginx invalid, it removes it again so
the host is never left unable to reload.
USAGE
    exit 0
fi

# ─────────────────────────── helpers ───────────────────────────

log()  { printf '\033[0;36m==>\033[0m %s\n' "${*}"; }
ok()   { printf '    \033[0;32m✓\033[0m %s\n' "${*}"; }
warn() { printf '    \033[0;33m!\033[0m %s\n' "${*}" >&2; }
die()  { printf '\033[0;31mERROR:\033[0m %s\n' "${*}" >&2; exit 1; }

have() { command -v "${1}" >/dev/null 2>&1; }

# ─────────────────────────── preflight ───────────────────────────

log "Checking prerequisites"

[[ "${EUID}" -eq 0 ]] || die "run this as root (sudo ${0})"

have docker || die "docker is not installed"
docker compose version >/dev/null 2>&1 \
    || die "the docker compose plugin is missing (docker-compose-plugin)"
have nginx || die "nginx is not installed"
docker info >/dev/null 2>&1 || die "the docker daemon is not running"

[[ -n "${YTDLR_IMAGE}" ]] \
    || die "set YTDLR_IMAGE to the image your GitHub Actions workflow publishes,
       e.g. YTDLR_IMAGE=ghcr.io/you/ytdlr:latest
       It must be built from the multi-user branch: the single-user build has
       no authentication and must not be exposed on a public domain."

ENV_FILE="${INSTALL_DIR}/ytdlr.env"

# Re-running without re-supplying the secret keeps the one already installed,
# so an update does not require handling it again.
if [[ -z "${OIDC_CLIENT_SECRET}" && -f "${ENV_FILE}" ]]; then
    OIDC_CLIENT_SECRET="$(sed -n 's/^YTDLR_OIDC_CLIENT_SECRET=//p' "${ENV_FILE}" | head -1)"
    [[ -n "${OIDC_CLIENT_SECRET}" ]] && ok "reusing the client secret already in ${ENV_FILE}"
fi

[[ -n "${OIDC_CLIENT_SECRET}" ]] \
    || die "set YTDLR_OIDC_CLIENT_SECRET to the Kanidm client secret.
       Get it with:
         kanidm system oauth2 show-basic-secret ytdlr --name idm_admin"

# The app refuses to start when these disagree, because the OIDC redirect
# would point somewhere nginx does not route. Fail here with a clearer message.
case "${PUBLIC_URL}" in
    https://*) : ;;
    *) die "PUBLIC_URL must be https (got '${PUBLIC_URL}'); session cookies are
       issued with the Secure flag and browsers discard them over plain http" ;;
esac
[[ "${PUBLIC_URL}" == *"${BASE_PATH}" ]] \
    || die "PUBLIC_URL ('${PUBLIC_URL}') must end with BASE_PATH ('${BASE_PATH}')"

ok "docker, compose plugin and nginx present"

# ─────────────────────────── account and dirs ───────────────────────────

log "Creating the service account and directories"

if ! getent group "${SERVICE_USER}" >/dev/null; then
    groupadd --system "${SERVICE_USER}"
    ok "group ${SERVICE_USER} created"
fi

if ! getent passwd "${SERVICE_USER}" >/dev/null; then
    useradd --system --gid "${SERVICE_USER}" --shell /sbin/nologin \
            --home-dir "${INSTALL_DIR}" --no-create-home "${SERVICE_USER}"
    ok "user ${SERVICE_USER} created"
fi

# The container runs with these numerically; read them rather than assume.
SERVICE_UID="$(id -u "${SERVICE_USER}")"
SERVICE_GID="$(id -g "${SERVICE_USER}")"
ok "running as uid ${SERVICE_UID}, gid ${SERVICE_GID}"

install -d -m 0755 -o root -o root "${INSTALL_DIR}"
install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" "${DB_DIR}" "${MEDIA_DIR}"
ok "${INSTALL_DIR}, ${DB_DIR}, ${MEDIA_DIR}"

if [[ -n "${COOKIES_SRC}" ]]; then
    [[ -f "${COOKIES_SRC}" ]] || die "COOKIES_SRC '${COOKIES_SRC}' does not exist"
    # Deliberately writable: yt-dlp writes the jar back, which is what keeps a
    # YouTube session from expiring within a day.
    install -m 0600 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
            "${COOKIES_SRC}" "${INSTALL_DIR}/cookies.txt"
    ok "cookie jar installed"
fi

# ─────────────────────────── SELinux ───────────────────────────

SELINUX_ON=0
if have getenforce && [[ "$(getenforce)" != "Disabled" ]]; then
    SELINUX_ON=1
    log "Configuring SELinux"
    # Without this nginx cannot open a socket to the container's port and
    # every request is a 502 with a denial in the audit log.
    if [[ "$(getsebool httpd_can_network_connect | awk '{print $3}')" != "on" ]]; then
        setsebool -P httpd_can_network_connect on
        ok "httpd_can_network_connect enabled"
    else
        ok "httpd_can_network_connect already on"
    fi
fi

# ─────────────────────────── configuration ───────────────────────────

log "Writing configuration"

# :z relabels shared, so another container could still read the media tree.
VOL_SUFFIX=""
[[ "${SELINUX_ON}" -eq 1 ]] && VOL_SUFFIX=":z"

COOKIE_VOLUME=""
COOKIE_ENV=""
if [[ -n "${COOKIES_SRC}" ]]; then
    COOKIE_VOLUME="      - ${INSTALL_DIR}/cookies.txt:/config/cookies.txt${VOL_SUFFIX}"
    COOKIE_ENV="YTDLR_COOKIES_FILE=/config/cookies.txt"
fi

RATE_ENV=""
[[ -n "${RATE_LIMIT}" ]] && RATE_ENV="YTDLR_RATE_LIMIT=${RATE_LIMIT}"

umask 027
cat > "${ENV_FILE}" <<EOF
# Written by install-ytdlr.sh. Holds the OIDC client secret: mode 0640.
YTDLR_BIND=0.0.0.0:8080
YTDLR_DOWNLOAD_DIR=/data/downloads
YTDLR_DATA_DIR=/data/db

# Served under a sub-path: nginx strips the prefix, and this is what makes
# the UI emit prefixed URLs and scopes the session cookie to this app alone.
YTDLR_BASE_PATH=${BASE_PATH}
YTDLR_PUBLIC_URL=${PUBLIC_URL}

YTDLR_OIDC_ISSUER=${OIDC_ISSUER}
YTDLR_OIDC_CLIENT_ID=${OIDC_CLIENT_ID}
YTDLR_OIDC_CLIENT_SECRET=${OIDC_CLIENT_SECRET}
YTDLR_OIDC_ADMIN_GROUP=${OIDC_ADMIN_GROUP}
YTDLR_OIDC_SCOPES=openid profile email groups

# Behind TLS-terminating nginx, so the Secure flag is correct.
YTDLR_COOKIE_SECURE=true

YTDLR_CONCURRENCY=${CONCURRENCY}
YTDLR_DEFAULT_QUALITY=${DEFAULT_QUALITY}
YTDLR_DEFAULT_AUDIO_FORMAT=${DEFAULT_AUDIO_FORMAT}
YTDLR_SCHEDULER_TICK_SECS=${SCHEDULER_TICK_SECS}
YTDLR_SQLITE_JOURNAL_MODE=wal
${RATE_ENV}
${COOKIE_ENV}
YTDLR_LOG=${LOG_LEVEL}
EOF
chown root:"${SERVICE_USER}" "${ENV_FILE}"
chmod 0640 "${ENV_FILE}"
ok "${ENV_FILE}"

cat > "${INSTALL_DIR}/docker-compose.yml" <<EOF
# Written by install-ytdlr.sh. Local edits are overwritten on the next run.
services:
  ytdlr:
    image: ${YTDLR_IMAGE}
    container_name: ytdlr
    restart: unless-stopped

    # The image bakes in no uid; this is the account that owns the data below.
    user: "${SERVICE_UID}:${SERVICE_GID}"

    # Loopback only. nginx is the only route in.
    ports:
      - "${BIND_ADDRESS}:${HOST_PORT}:8080"

    env_file:
      - ${ENV_FILE}

    volumes:
      - ${MEDIA_DIR}:/data/downloads${VOL_SUFFIX}
      - ${DB_DIR}:/data/db${VOL_SUFFIX}
${COOKIE_VOLUME}

    security_opt:
      - no-new-privileges:true

    deploy:
      resources:
        limits:
          memory: ${MEMORY_LIMIT}

    healthcheck:
      test: ["CMD", "curl", "-fsS", "http://127.0.0.1:8080/healthz"]
      interval: 30s
      timeout: 5s
      start_period: 15s
      retries: 3

    logging:
      driver: json-file
      options:
        max-size: "10m"
        max-file: "3"
EOF
chmod 0644 "${INSTALL_DIR}/docker-compose.yml"
ok "${INSTALL_DIR}/docker-compose.yml"
umask 022

# ─────────────────────────── nginx ───────────────────────────

log "Configuring nginx"

# Establish whether nginx was already healthy. If it was not, a failure
# after writing the snippet is not this script's doing, and saying so saves
# chasing the wrong thing.
NGINX_WAS_OK=1
nginx -t >/dev/null 2>&1 || NGINX_WAS_OK=0
if [[ "${NGINX_WAS_OK}" -eq 0 ]]; then
    nginx -t || true
    die "nginx is already rejecting its current configuration, before this
       script changed anything. Fix that first; nothing has been written to
       ${NGINX_SNIPPET_DIR}."
fi

install -d -m 0755 "${NGINX_SNIPPET_DIR}"
SNIPPET="${NGINX_SNIPPET_DIR}/ytdlr.conf"

cat > "${SNIPPET}" <<EOF
# Written by install-ytdlr.sh. Included by the ${DOMAIN} server block.

# Without this, a request to ${BASE_PATH} with no trailing slash does not
# match the prefix location below.
location = ${BASE_PATH} {
    return 301 ${BASE_PATH}/;
}

location ${BASE_PATH}/ {
    # The trailing slash strips the prefix, so the app keeps its routes
    # mounted at "/" and only the UI knows about the sub-path.
    proxy_pass http://${BIND_ADDRESS}:${HOST_PORT}/;

    proxy_http_version 1.1;
    proxy_set_header Host               \$host;
    proxy_set_header X-Real-IP          \$remote_addr;
    proxy_set_header X-Forwarded-For    \$proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto  \$scheme;
    proxy_set_header X-Forwarded-Prefix ${BASE_PATH};
    proxy_set_header Connection         "";

    # Progress is streamed over server-sent events. With default buffering
    # nginx holds the stream and downloads look frozen in the UI.
    proxy_buffering off;
    proxy_cache off;
    proxy_read_timeout 1h;
    proxy_send_timeout 1h;

    # Media is served with range requests so the player can seek.
    client_max_body_size 0;
    proxy_max_temp_file_size 0;
}
EOF
chmod 0644 "${SNIPPET}"
ok "${SNIPPET}"

INCLUDE_LINE="    include ${NGINX_SNIPPET_DIR}/*.conf;"

# The snippet is inert unless the server block includes the directory. Adding
# that line is only done when a vhost is named explicitly, because the file in
# question already serves several other services.
if [[ -n "${VHOST_FILE}" ]]; then
    [[ -f "${VHOST_FILE}" ]] || die "VHOST_FILE '${VHOST_FILE}' does not exist"
    if grep -qF "${NGINX_SNIPPET_DIR}" "${VHOST_FILE}"; then
        ok "include already present in ${VHOST_FILE}"
    else
        cp -a "${VHOST_FILE}" "${VHOST_FILE}.bak.$(date +%Y%m%d%H%M%S)"
        # Insert after the last 'server_name' line mentioning the domain.
        ANCHOR="$(grep -n "server_name.*${DOMAIN}" "${VHOST_FILE}" | tail -1 | cut -d: -f1)"
        [[ -n "${ANCHOR}" ]] \
            || die "could not find a 'server_name ... ${DOMAIN}' line in ${VHOST_FILE};
       add this inside the TLS server block yourself:
       ${INCLUDE_LINE}"
        sed -i "${ANCHOR}a\\${INCLUDE_LINE}" "${VHOST_FILE}"
        ok "include added to ${VHOST_FILE} (backup kept alongside it)"
    fi
fi

# nginx was valid a moment ago, so anything wrong now came from this script.
# Back the change out rather than leaving a host that serves other sites
# unable to reload.
if ! nginx -t >/dev/null 2>&1; then
    nginx -t || true
    rm -f "${SNIPPET}"
    if [[ -n "${VHOST_FILE}" ]]; then
        LATEST_BACKUP="$(find "$(dirname "${VHOST_FILE}")" -maxdepth 1 \
            -name "$(basename "${VHOST_FILE}").bak.*" 2>/dev/null | sort | tail -1)"
        [[ -n "${LATEST_BACKUP}" ]] && mv -f "${LATEST_BACKUP}" "${VHOST_FILE}"
    fi
    if nginx -t >/dev/null 2>&1; then
        die "the generated nginx config was rejected, so it has been removed
       and nginx is back to its previous working state. Nothing was started."
    else
        die "the generated nginx config was rejected and backing it out did
       not restore a valid config. Inspect 'nginx -t' before reloading."
    fi
fi
ok "nginx configuration valid"

# ─────────────────────────── start ───────────────────────────

if [[ "${NO_START}" -eq 1 ]]; then
    log "--no-start given: configuration written, nothing pulled or started"
    exit 0
fi

if [[ -n "${REGISTRY_TOKEN}" ]]; then
    log "Logging in to ghcr.io"
    printf '%s' "${REGISTRY_TOKEN}" | docker login ghcr.io -u "${REGISTRY_USER}" --password-stdin
fi

log "Pulling the image and starting the service"
docker compose -f "${INSTALL_DIR}/docker-compose.yml" pull
docker compose -f "${INSTALL_DIR}/docker-compose.yml" up -d
ok "container started"

log "Waiting for the service to answer"
HEALTH_URL="http://${BIND_ADDRESS}:${HOST_PORT}/healthz"
for _ in $(seq 1 30); do
    if curl -fsS --max-time 2 "${HEALTH_URL}" >/dev/null 2>&1; then
        ok "healthy at ${HEALTH_URL}"
        break
    fi
    sleep 2
done

if ! curl -fsS --max-time 2 "${HEALTH_URL}" >/dev/null 2>&1; then
    warn "the service did not become healthy; recent logs:"
    docker compose -f "${INSTALL_DIR}/docker-compose.yml" logs --tail 30 ytdlr >&2 || true
    die "startup failed"
fi

systemctl reload nginx
ok "nginx reloaded"

# ─────────────────────────── verify ───────────────────────────

log "Verifying"

if nginx -T 2>/dev/null | grep -qF "location ${BASE_PATH}/"; then
    ok "${BASE_PATH} is live in the running nginx config"
else
    warn "the snippet is not in the running nginx config, so ${BASE_PATH} will 404."
    warn "Add this line inside the TLS server block for ${DOMAIN} and reload:"
    warn "${INCLUDE_LINE}"
    warn "Or re-run with VHOST_FILE=/etc/nginx/conf.d/${DOMAIN}.conf to have it added."
fi

echo
log "Done"
echo "    URL      ${PUBLIC_URL}"
echo "    Admins   members of the Kanidm group '${OIDC_ADMIN_GROUP}'"
echo "    Media    ${MEDIA_DIR}"
echo "    Database ${DB_DIR}"
echo "    Config   ${ENV_FILE}"
echo
echo "    Logs     docker compose -f ${INSTALL_DIR}/docker-compose.yml logs -f"
echo "    Update   re-run this script (the client secret is reused)"
