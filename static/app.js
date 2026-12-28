/* ytdlr frontend — no build step, no dependencies. */
'use strict';

// ── Helpers ──────────────────────────────────────────────

const $  = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));

/**
 * URL prefix when served under a sub-path (e.g. "/ytdlr" behind nginx).
 * Injected by the server; empty at a domain root. Every request below is
 * built from it, so the same bundle works either way.
 */
const BASE = (window.YTDLR_BASE || '').replace(/\/+$/, '');

/** The signed-in user, or null until /api/me says otherwise. */
let me = null;

/** Shown when a request comes back 401, and at startup before sign-in. */
function showGate(note) {
  const gate = $('#gate');
  gate.hidden = false;
  $('#whoami').hidden = true;
  const n = $('#gate-note');
  if (note) { n.textContent = note; n.hidden = false; } else { n.hidden = true; }
}

function hideGate() {
  $('#gate').hidden = true;
}

async function api(path, opts = {}) {
  const headers = Object.assign({}, opts.headers);
  if (opts.body) headers['Content-Type'] = 'application/json';

  // The session cookie travels automatically; nothing is kept in JS.
  const res = await fetch(BASE + path, Object.assign({}, opts, { headers, credentials: 'same-origin' }));

  if (res.status === 401) {
    me = null;
    showGate();
    throw new Error('not signed in');
  }

  if (!res.ok) {
    let msg = `HTTP ${res.status}`;
    try { const j = await res.json(); if (j.error) msg = j.error; } catch (_) {}
    throw new Error(msg);
  }
  return res.status === 204 ? null : res.json();
}

/**
 * Media is served from a plain path: the session cookie is sent with the
 * request by the browser, so no credential ever appears in a URL.
 */
function mediaUrl(relPath) {
  return BASE + '/media/' + relPath.split('/').map(encodeURIComponent).join('/');
}

function bytes(n) {
  if (n === null || n === undefined) return '';
  const u = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let i = 0, v = Number(n);
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return `${v.toFixed(v < 10 && i > 0 ? 1 : 0)} ${u[i]}`;
}

function duration(secs) {
  if (!secs && secs !== 0) return '';
  const s = Math.round(secs);
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
  const pad = (x) => String(x).padStart(2, '0');
  return h > 0 ? `${h}:${pad(m)}:${pad(r)}` : `${m}:${pad(r)}`;
}

function ago(iso) {
  if (!iso) return 'never';
  const then = new Date(iso).getTime();
  if (Number.isNaN(then)) return 'never';
  const mins = Math.round((Date.now() - then) / 60000);
  if (mins < 1) return 'just now';
  if (mins < 60) return `${mins}m ago`;
  const hrs = Math.round(mins / 60);
  if (hrs < 24) return `${hrs}h ago`;
  return `${Math.round(hrs / 24)}d ago`;
}

/** Build an element with text set safely — never innerHTML with server data. */
function el(tag, props = {}, kids = []) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (v === null || v === undefined || v === false) continue;
    if (k === 'text') n.textContent = v;
    else if (k === 'class') n.className = v;
    else if (k === 'dataset') Object.assign(n.dataset, v);
    else if (k.startsWith('on')) n.addEventListener(k.slice(2), v);
    else n.setAttribute(k, v === true ? '' : v);
  }
  for (const kid of [].concat(kids)) {
    if (kid) n.appendChild(typeof kid === 'string' ? document.createTextNode(kid) : kid);
  }
  return n;
}

function flash(node, msg, kind) {
  node.textContent = msg;
  node.dataset.kind = kind || '';
  if (kind !== 'err') {
    setTimeout(() => { if (node.textContent === msg) { node.textContent = ''; node.dataset.kind = ''; } }, 4000);
  }
}

// ── Tab switching ────────────────────────────────────────

$$('.tab').forEach((tab) => {
  tab.addEventListener('click', () => {
    $$('.tab').forEach((t) => t.classList.toggle('is-active', t === tab));
    $$('.view').forEach((v) => v.classList.toggle('is-active', v.id === `view-${tab.dataset.view}`));
    if (tab.dataset.view === 'lib') loadLibrary();
    if (tab.dataset.view === 'subs') loadSubs();
    if (tab.dataset.view === 'acct') loadTokens();
    if (tab.dataset.view === 'admin') loadAdmin();
  });
});

// ── Download form ────────────────────────────────────────

const kindRadios = $$('input[name="kind"]');
const fieldQuality = $('#field-quality');
const fieldAudioFmt = $('#field-audiofmt');

function syncKindFields() {
  const audio = $('input[name="kind"]:checked').value === 'audio';
  fieldQuality.hidden = audio;
  fieldAudioFmt.hidden = !audio;
}
kindRadios.forEach((r) => r.addEventListener('change', syncKindFields));
syncKindFields();

$('#dl-playlist').addEventListener('change', (e) => {
  $('#field-plimit').hidden = !e.target.checked;
});

$('#dl-probe').addEventListener('click', async () => {
  const url = $('#dl-url').value.trim();
  const box = $('#probe-result');
  if (!url) { flash($('#dl-msg'), 'Paste a URL first.', 'err'); return; }

  const btn = $('#dl-probe');
  btn.disabled = true;
  btn.textContent = 'Checking…';
  box.hidden = false;
  box.replaceChildren(el('span', { class: 'item-sub', text: 'Reading metadata…' }));

  try {
    const info = await api(`/api/probe?url=${encodeURIComponent(url)}`);
    const meta = el('div', { class: 'probe-meta' }, [
      el('strong', { text: info.title || '(untitled)' }),
      el('span', {
        text: [info.uploader, info.extractor, duration(info.duration),
               info.is_playlist ? 'playlist' : null].filter(Boolean).join(' · '),
      }),
    ]);
    box.replaceChildren(
      info.thumbnail ? el('img', { src: info.thumbnail, alt: '', loading: 'lazy' }) : el('div', { class: 'thumb-ph', text: 'no art' }),
      meta,
    );
    if (info.is_playlist) $('#dl-playlist').checked = true, $('#field-plimit').hidden = false;
  } catch (e) {
    box.replaceChildren(el('span', { class: 'item-err', text: e.message }));
  } finally {
    btn.disabled = false;
    btn.textContent = 'Preview';
  }
});

$('#dl-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  const btn = $('#dl-submit');
  const kind = $('input[name="kind"]:checked').value;
  const payload = {
    url: $('#dl-url').value.trim(),
    kind,
    playlist: $('#dl-playlist').checked,
    playlist_limit: Number($('#dl-plimit').value || 0),
  };
  if (kind === 'audio') payload.audio_format = $('#dl-audiofmt').value;
  else payload.quality = $('#dl-quality').value;

  btn.disabled = true;
  try {
    const r = await api('/api/downloads', { method: 'POST', body: JSON.stringify(payload) });
    flash($('#dl-msg'), `Queued ${r.queued} item${r.queued === 1 ? '' : 's'}.`, 'ok');
    $('#dl-url').value = '';
    $('#probe-result').hidden = true;
    refreshAll();
  } catch (e) {
    flash($('#dl-msg'), e.message, 'err');
  } finally {
    btn.disabled = false;
  }
});

// ── Queue rendering ──────────────────────────────────────

let downloads = [];

function renderDownloads() {
  const filter = $('#q-filter').value;
  const list = $('#dl-list');
  const rows = filter ? downloads.filter((d) => d.status === filter) : downloads;

  if (!rows.length) {
    list.replaceChildren(el('div', { class: 'list-empty', text: 'Nothing here yet.' }));
    return;
  }

  list.replaceChildren(...rows.map((d) => {
    const thumb = d.thumbnail
      ? el('img', { class: 'thumb', src: d.thumbnail, alt: '', loading: 'lazy' })
      : el('div', { class: 'thumb-ph', text: d.kind === 'audio' ? 'audio' : 'video' });

    const subParts = [
      el('span', { class: 'badge', dataset: { s: d.status }, text: d.status }),
      d.uploader ? el('span', { text: d.uploader }) : null,
      d.duration ? el('span', { text: duration(d.duration) }) : null,
      d.filesize ? el('span', { text: bytes(d.filesize) }) : null,
      d.status === 'running' && d.speed ? el('span', { text: `${d.speed}${d.eta ? ` · ETA ${d.eta}` : ''}` }) : null,
      d.extractor ? el('span', { class: 'sep', text: d.extractor }) : null,
    ].filter(Boolean);

    const body = el('div', { class: 'item-body' }, [
      el('p', { class: 'item-title' }, [
        el('a', { href: d.url, target: '_blank', rel: 'noreferrer noopener',
                  text: d.title || d.url }),
      ]),
      el('div', { class: 'item-sub' }, subParts),
      d.error ? el('div', { class: 'item-err', text: d.error }) : null,
    ].filter(Boolean));

    const actions = el('div', { class: 'item-actions' });
    if (d.status === 'done' && d.filepath) {
      actions.append(
        el('button', { class: 'btn ghost small', text: 'Play',
                       onclick: () => openPlayer(d.filepath, d.title || d.filepath, d.kind) }),
        el('a', { class: 'btn ghost small', href: mediaUrl(d.filepath), download: '', text: 'Save' }),
      );
    }
    if (d.status === 'running' || d.status === 'queued') {
      actions.append(el('button', { class: 'btn ghost small', text: 'Cancel',
                                    onclick: () => act(`/api/downloads/${d.id}/cancel`) }));
    }
    if (d.status === 'error' || d.status === 'cancelled') {
      actions.append(el('button', { class: 'btn ghost small', text: 'Retry',
                                    onclick: () => act(`/api/downloads/${d.id}/retry`) }));
    }
    actions.append(el('button', {
      class: 'btn ghost small danger', text: 'Remove',
      onclick: async () => {
        const withFile = d.filepath
          ? confirm('Delete the downloaded file from disk as well?\n\nOK = delete file, Cancel = keep file')
          : false;
        await act(`/api/downloads/${d.id}?delete_file=${withFile}`, 'DELETE');
      },
    }));

    const item = el('div', { class: 'item', dataset: { id: d.id } }, [thumb, body, actions]);

    if (d.status === 'running') {
      const bar = el('div', { class: 'bar' }, [el('i', { style: `width:${d.progress || 0}%` })]);
      item.appendChild(bar);
    }
    return item;
  }));
}

/** Update just the moving parts, so SSE ticks do not rebuild the list. */
function applyProgress(ev) {
  const row = downloads.find((d) => d.id === ev.id);
  if (row) { row.progress = ev.progress; row.speed = ev.speed; row.eta = ev.eta; }

  const node = $(`.item[data-id="${ev.id}"]`);
  if (!node) return;
  const fill = $('.bar > i', node);
  if (fill) fill.style.width = `${ev.progress}%`;
}

$('#q-filter').addEventListener('change', renderDownloads);

$('#btn-clear').addEventListener('click', async () => {
  if (!confirm('Remove completed, failed and cancelled entries from the list?\nFiles on disk are kept.')) return;
  await act('/api/downloads/clear?status=done,error,cancelled', 'POST');
});

async function act(path, method = 'POST') {
  try { await api(path, { method }); refreshAll(); }
  catch (e) { alert(e.message); }
}

// ── Subscriptions ────────────────────────────────────────

$('#sub-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  const msg = $('#sub-msg');
  const payload = {
    url: $('#sub-url').value.trim(),
    name: $('#sub-name').value.trim() || null,
    folder: $('#sub-folder').value.trim() || null,
    kind: $('#sub-kind').value,
    interval_mins: Number($('#sub-interval').value),
    fetch_limit: Number($('#sub-limit').value || 10),
    backfill: $('#sub-backfill').checked,
    quality: $('#sub-quality').value,
  };

  flash(msg, 'Reading channel…', '');
  try {
    const sub = await api('/api/subscriptions', { method: 'POST', body: JSON.stringify(payload) });
    flash(msg, `Subscribed to ${sub.name}.`, 'ok');
    $('#sub-form').reset();
    loadSubs();
  } catch (e) {
    flash(msg, e.message, 'err');
  }
});

async function loadSubs() {
  const list = $('#sub-list');
  try {
    const subs = await api('/api/subscriptions');
    if (!subs.length) {
      list.replaceChildren(el('div', { class: 'list-empty', text: 'No subscriptions yet.' }));
      return;
    }
    list.replaceChildren(...subs.map((s) => {
      const enabled = s.enabled === 1;
      const body = el('div', { class: 'item-body' }, [
        el('p', { class: 'item-title' }, [
          el('a', { href: s.url, target: '_blank', rel: 'noreferrer noopener', text: s.name }),
        ]),
        el('div', { class: 'item-sub' }, [
          el('span', { class: `badge${enabled ? '' : ' off'}`, dataset: { s: enabled ? 'done' : '' },
                       text: enabled ? 'active' : 'paused' }),
          el('span', { text: s.kind === 'audio' ? 'audio only' : 'video' }),
          el('span', { text: `every ${s.interval_mins}m` }),
          el('span', { text: `checks ${s.fetch_limit || 'all'} items` }),
          el('span', { class: 'sep', text: `polled ${ago(s.last_polled)}` }),
        ]),
        s.last_error ? el('div', { class: 'item-err', text: s.last_error }) : null,
      ].filter(Boolean));

      const actions = el('div', { class: 'item-actions' }, [
        el('button', { class: 'btn ghost small', text: 'Check now',
                       onclick: () => act(`/api/subscriptions/${s.id}/poll`) }),
        el('button', {
          class: 'btn ghost small', text: enabled ? 'Pause' : 'Resume',
          onclick: async () => {
            await api(`/api/subscriptions/${s.id}`, {
              method: 'PATCH', body: JSON.stringify({ enabled: !enabled }),
            });
            loadSubs();
          },
        }),
        el('button', {
          class: 'btn ghost small danger', text: 'Delete',
          onclick: async () => {
            if (!confirm(`Unsubscribe from ${s.name}?\nDownloaded files are kept.`)) return;
            await api(`/api/subscriptions/${s.id}`, { method: 'DELETE' });
            loadSubs();
          },
        }),
      ]);

      return el('div', { class: 'item' }, [el('div', { class: 'thumb-ph', text: 'feed' }), body, actions]);
    }));
  } catch (e) {
    list.replaceChildren(el('div', { class: 'list-empty', text: e.message }));
  }
}

// ── Library ──────────────────────────────────────────────

let libTimer = null;
$('#lib-search').addEventListener('input', () => {
  clearTimeout(libTimer);
  libTimer = setTimeout(loadLibrary, 250);
});
$('#lib-kind').addEventListener('change', loadLibrary);
$('#lib-refresh').addEventListener('click', loadLibrary);

async function loadLibrary() {
  const list = $('#lib-list');
  const params = new URLSearchParams();
  const kind = $('#lib-kind').value;
  const search = $('#lib-search').value.trim();
  if (kind) params.set('kind', kind);
  if (search) params.set('search', search);

  try {
    const files = await api(`/api/library?${params}`);
    if (!files.length) {
      list.replaceChildren(el('div', { class: 'list-empty', text: 'No media files found.' }));
      return;
    }
    list.replaceChildren(...files.map((f) => el('div', { class: 'item' }, [
      el('div', { class: 'thumb-ph', text: f.kind }),
      el('div', { class: 'item-body' }, [
        el('p', { class: 'item-title', text: f.name }),
        el('div', { class: 'item-sub' }, [
          el('span', { text: bytes(f.size) }),
          f.owner ? el('span', { class: 'badge', text: f.owner }) : null,
          el('span', { class: 'sep', text: f.path }),
        ].filter(Boolean)),
      ]),
      el('div', { class: 'item-actions' }, [
        el('button', { class: 'btn ghost small', text: 'Play',
                       onclick: () => openPlayer(f.path, f.name, f.kind) }),
        el('a', { class: 'btn ghost small', href: mediaUrl(f.path), download: '', text: 'Save' }),
        el('button', {
          class: 'btn ghost small danger', text: 'Delete',
          onclick: async () => {
            if (!confirm(`Permanently delete ${f.name} from disk?`)) return;
            try {
              await api('/media/' + f.path.split('/').map(encodeURIComponent).join('/'),
                        { method: 'DELETE' });  // api() prefixes BASE
              loadLibrary();
            } catch (e) { alert(e.message); }
          },
        }),
      ]),
    ])));
  } catch (e) {
    list.replaceChildren(el('div', { class: 'list-empty', text: e.message }));
  }
}

// ── Player ───────────────────────────────────────────────

function openPlayer(path, title, kind) {
  const isAudio = kind === 'audio' || /\.(mp3|m4a|opus|ogg|flac|wav|aac)$/i.test(path);
  $('#player-title').textContent = title;
  $('#player-slot').replaceChildren(el(isAudio ? 'audio' : 'video', {
    src: mediaUrl(path), controls: true, autoplay: true, preload: 'metadata',
  }));
  $('#player').hidden = false;
}

function closePlayer() {
  $('#player').hidden = true;
  $('#player-slot').replaceChildren();
}

$('#player-close').addEventListener('click', closePlayer);
$('#player').addEventListener('click', (e) => { if (e.target.id === 'player') closePlayer(); });
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') closePlayer(); });

// ── yt-dlp updater ───────────────────────────────────────

$('#btn-update').addEventListener('click', async () => {
  const btn = $('#btn-update');
  btn.disabled = true;
  flash($('#update-msg'), 'Updating…', '');
  try {
    const r = await api('/api/ytdlp/update', { method: 'POST' });
    const last = (r.output || '').trim().split('\n').pop() || 'done';
    flash($('#update-msg'), last, 'ok');
    loadStats();
  } catch (e) {
    flash($('#update-msg'), e.message, 'err');
  } finally {
    btn.disabled = false;
  }
});

// ── Polling + live updates ───────────────────────────────

async function loadStats() {
  try {
    const s = await api('/api/stats');
    $('#s-queued').textContent = s.queued;
    $('#s-running').textContent = s.running;
    $('#s-done').textContent = s.done;
    $('#s-error').textContent = s.error;
    $('#s-subs').textContent = s.subscriptions;
    $('#s-ver').textContent = s.ytdlp_version;

    const active = s.queued + s.running;
    const pill = $('#queue-count');
    pill.textContent = active;
    pill.dataset.zero = active === 0 ? '1' : '0';
  } catch (_) { /* the connection dot already reports trouble */ }
}

async function loadDownloads() {
  try {
    downloads = await api('/api/downloads?limit=300');
    renderDownloads();
  } catch (_) {}
}

function refreshAll() {
  loadStats();
  loadDownloads();
}

function setConn(state, text) {
  const n = $('#conn');
  n.dataset.state = state;
  $('.status-text', n).textContent = text;
}

/* SSE keeps the UI live; a slow interval is the fallback if it drops. */
function connectEvents() {
  // EventSource cannot set headers, but it does send cookies same-origin.
  const es = new EventSource(BASE + '/api/events');
  let changeTimer = null;

  es.onopen = () => setConn('live', 'live');

  es.onmessage = (msg) => {
    let ev;
    try { ev = JSON.parse(msg.data); } catch (_) { return; }

    if (ev.type === 'progress') {
      applyProgress(ev);
    } else if (ev.type === 'changed') {
      // Coalesce bursts: a playlist enqueue fires one event per item.
      clearTimeout(changeTimer);
      changeTimer = setTimeout(refreshAll, 300);
    }
  };

  es.onerror = () => {
    setConn('down', 'reconnecting');
    es.close();
    setTimeout(connectEvents, 3000);
  };
}

// ── Account: API tokens ─────────────────────────────────

async function loadTokens() {
  const list = $('#token-list');
  try {
    const tokens = await api('/api/tokens');
    if (!tokens.length) {
      list.replaceChildren(el('div', { class: 'list-empty', text: 'No tokens yet.' }));
      return;
    }
    list.replaceChildren(...tokens.map((t) => el('div', { class: 'item' }, [
      el('div', { class: 'thumb-ph', text: 'key' }),
      el('div', { class: 'item-body' }, [
        el('p', { class: 'item-title', text: t.name }),
        el('div', { class: 'item-sub' }, [
          el('span', { class: 'mono', text: `ytdlr_pat_${t.hint}…` }),
          el('span', { class: 'sep', text: `created ${ago(t.created_at)}` }),
          el('span', { text: t.last_used ? `last used ${ago(t.last_used)}` : 'never used' }),
        ]),
      ]),
      el('div', { class: 'item-actions' }, [
        el('button', {
          class: 'btn ghost small danger', text: 'Revoke',
          onclick: async () => {
            if (!confirm(`Revoke "${t.name}"?\nAnything using it stops working immediately.`)) return;
            try { await api(`/api/tokens/${t.id}`, { method: 'DELETE' }); loadTokens(); }
            catch (e) { alert(e.message); }
          },
        }),
      ]),
    ])));
  } catch (e) {
    list.replaceChildren(el('div', { class: 'list-empty', text: e.message }));
  }
}

$('#token-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  try {
    const r = await api('/api/tokens', {
      method: 'POST',
      body: JSON.stringify({ name: $('#token-name').value.trim() || null }),
    });
    $('#token-secret').textContent = r.secret;
    $('#token-reveal').hidden = false;
    $('#token-name').value = '';
    loadTokens();
  } catch (e) { alert(e.message); }
});

$('#token-copy').addEventListener('click', async () => {
  try {
    await navigator.clipboard.writeText($('#token-secret').textContent);
    $('#token-copy').textContent = 'Copied';
    setTimeout(() => { $('#token-copy').textContent = 'Copy'; }, 1500);
  } catch (_) {
    // Clipboard access can be denied; the value is selectable either way.
    alert('Could not copy. Select the token and copy it manually.');
  }
});

// ── Admin ───────────────────────────────────────────────

async function loadAdmin() {
  const list = $('#admin-users');
  try {
    const data = await api('/api/admin/users');

    list.replaceChildren(...data.users.map((u) => el('div', { class: 'item' }, [
      el('div', { class: 'thumb-ph', text: u.is_admin ? 'admin' : 'user' }),
      el('div', { class: 'item-body' }, [
        el('p', { class: 'item-title', text: u.display_name || u.username }),
        el('div', { class: 'item-sub' }, [
          el('span', { text: u.username }),
          u.email ? el('span', { text: u.email }) : null,
          el('span', { text: `${u.downloads} downloads` }),
          el('span', { text: `${u.subscriptions} subscriptions` }),
          el('span', { class: 'sep', text: u.last_login ? `seen ${ago(u.last_login)}` : 'never signed in' }),
        ].filter(Boolean)),
      ]),
      el('div', { class: 'item-actions' },
        u.id === me.user_id ? [el('span', { class: 'item-sub', text: 'you' })] : [
          el('button', {
            class: 'btn ghost small danger', text: 'Remove',
            onclick: async () => {
              if (!confirm(`Remove ${u.username}?\n\nTheir downloads become unclaimed rather than being deleted, and no media is removed.`)) return;
              try { await api(`/api/admin/users/${u.id}`, { method: 'DELETE' }); loadAdmin(); }
              catch (e) { alert(e.message); }
            },
          }),
        ]),
    ])));

    const total = data.unowned.downloads + data.unowned.subscriptions;
    $('#unowned-card').hidden = total === 0;
    if (total > 0) {
      $('#unowned-summary').replaceChildren(
        el('span', { text: `${data.unowned.downloads} downloads` }),
        el('span', { text: `${data.unowned.subscriptions} subscriptions` }),
      );
      $('#claim-user').replaceChildren(...data.users.map((u) =>
        el('option', { value: u.id, text: u.username })));
    }
  } catch (e) {
    list.replaceChildren(el('div', { class: 'list-empty', text: e.message }));
  }
}

$('#claim-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  const uid = $('#claim-user').value;
  if (!uid) return;
  if (!confirm('Assign all unclaimed downloads and subscriptions to this account?')) return;
  try {
    const r = await api('/api/admin/claim-unowned', {
      method: 'POST', body: JSON.stringify({ user_id: uid }),
    });
    alert(`Assigned ${r.downloads} downloads and ${r.subscriptions} subscriptions.`);
    loadAdmin();
    refreshAll();
  } catch (e) { alert(e.message); }
});

// ── Sign out ────────────────────────────────────────────

$('#btn-logout').addEventListener('click', async () => {
  try { await api('/auth/logout', { method: 'POST' }); } catch (_) {}
  location.reload();
});

// ── Startup ─────────────────────────────────────────────

/** Surface a login failure carried back on the URL by the callback. */
function noteFromUrl() {
  const p = new URLSearchParams(location.search);
  return p.get('error') || null;
}

async function start() {
  try {
    me = await api('/api/me');
  } catch (_) {
    // api() already raised the gate; explain why login is unavailable if so.
    try {
      const info = await fetch(BASE + '/auth/info', { credentials: 'same-origin' }).then((r) => r.json());
      if (!info.configured) {
        $('#gate-msg').textContent = 'This server has no identity provider configured.';
        $('#gate-login').hidden = true;
      }
    } catch (_) {}
    const note = noteFromUrl();
    if (note) showGate(note);
    return;
  }

  hideGate();
  $('#whoami').hidden = false;
  $('#whoami-name').textContent = me.display_name || me.username;
  $('#whoami-admin').hidden = !me.is_admin;
  $('.tab[data-view="admin"]').hidden = !me.is_admin;

  refreshAll();
  connectEvents();
  setInterval(refreshAll, 20000);
}

start();
