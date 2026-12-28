# Deploying ytdlr to example.com

Publishes ytdlr at `https://example.com/ytdlr`, behind the nginx that
already fronts the rest of the stack, authenticated against the Kanidm on
the same host.

```bash
ansible-galaxy collection install community.docker ansible.posix
ansible-vault encrypt_string --name ytdlr_oidc_client_secret '<secret>'  # paste into group_vars/all.yml
ansible-playbook -i inventory.ini deploy-ytdlr.yml --ask-vault-pass
```

## Before the first run

### 1. Create the OAuth2 client in Kanidm

OAuth2 clients are managed by `idm_admin`, not `admin`. Run these through
the tools container:

```bash
KAN="docker run --rm -it -v kanidm-config:/root/.config kanidm/tools:latest kanidm"

${KAN} login --name idm_admin

# Confidential client. The last argument is the app's public origin.
${KAN} system oauth2 create ytdlr "ytdlr" https://example.com/ytdlr --name idm_admin
${KAN} system oauth2 add-redirect-url ytdlr \
    https://example.com/ytdlr/auth/callback --name idm_admin

# Who may sign in, and who administers it.
${KAN} group create ytdlr_users  --name idm_admin
${KAN} group create ytdlr_admins --name idm_admin
${KAN} group add-members ytdlr_users  <you> --name idm_admin
${KAN} group add-members ytdlr_admins <you> --name idm_admin

# `openid` is mandatory; `groups` is what carries the admin mapping.
${KAN} system oauth2 update-scope-map ytdlr ytdlr_users \
    openid profile email groups --name idm_admin
${KAN} system oauth2 update-scope-map ytdlr ytdlr_admins \
    openid profile email groups --name idm_admin

# Nicer usernames in the UI: `alice`, not alice@idm.example.com.
${KAN} system oauth2 prefer-short-username ytdlr --name idm_admin

# This is ytdlr_oidc_client_secret.
${KAN} system oauth2 show-basic-secret ytdlr --name idm_admin
```

Do **not** enable `set-legacy-crypto` for this client. That switch exists for
apps that need RS256; ytdlr expects Kanidm's default ES256 and will reject
RS256 tokens.

### 2. Include the snippet in the vhost

The playbook writes `/etc/nginx/conf.d/example.com.d/ytdlr.conf` but will
not edit a server block already serving seven other services. Add this once,
inside the TLS `server { }` block for `example.com`:

```nginx
include /etc/nginx/conf.d/example.com.d/*.conf;
```

The playbook checks `nginx -T` afterwards and fails with this exact line if
the location did not end up in the running config, so a missed include shows
up as a failed play rather than a 404 later.

### 3. Fill in `group_vars/all.yml`

At minimum `ytdlr_image` (the GHCR image your Actions workflow publishes, from
the multi-user branch) and the vaulted `ytdlr_oidc_client_secret`. The play
refuses to run while either is still a placeholder.

## What it does on the host

| | |
|---|---|
| `/srv/ytdlr/db` | SQLite database, owned by the `ytdlr` system account |
| `/srv/ytdlr/media` | finished downloads |
| `/srv/ytdlr/ytdlr.env` | config including the client secret, mode `0640` |
| `127.0.0.1:8089` | the container's only published port |
| `httpd_can_network_connect` | SELinux boolean, so nginx may proxy to it |

Nothing is opened in firewalld: the port is on loopback and nginx is the only
way in.

## Notes

**Sub-path hosting.** nginx strips `/ytdlr` and the app stays mounted at `/`;
`YTDLR_BASE_PATH` is what makes the UI emit prefixed URLs. `YTDLR_PUBLIC_URL`
must end with the same prefix or the app refuses to start, because the OIDC
redirect would otherwise point somewhere nginx does not route.

**Session cookie** is scoped to `/ytdlr`, so it is not sent to Immich,
Nextcloud, BookStack or anything else on the domain.

**SELinux.** Volumes are mounted `:z` (shared) rather than `:Z` (private), so
another container could still read the media tree. Without
`httpd_can_network_connect`, nginx gets a denial and every request is a 502.

**Updating** is a re-run: the play pulls the image every time and recreates
the container when the image or config changed.

```bash
ansible-playbook -i inventory.ini deploy-ytdlr.yml --ask-vault-pass
```

**Members-only YouTube content.** Point `ytdlr_cookies_src` at a Netscape
`cookies.txt` on the control machine and it is installed at `0600` and
mounted. It is deliberately writable: yt-dlp writes the jar back, which is
what keeps the session from expiring within a day.
