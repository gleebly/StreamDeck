// StreamDeck Desktop page. Talks to the app only through window.ipc.postMessage (requests) and
// window.__streamdeck.receive (answers and pushed state). Every piece of text from the host, its files or a device is
// put on the page with textContent or setAttribute, never parsed as HTML.
'use strict';

(function () {
  const SVG_NS = 'http://www.w3.org/2000/svg';
  // Starting or restarting the host through systemd may take a while; the app gives up on its own before this.
  const REQUEST_TIMEOUT_MS = 45000;
  const LOG_FOLLOW_MS = 3000;
  const MAX_NAME_CHARS = 48;
  const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/;
  const BROWSER_NAME = /^[A-Za-z0-9 ._()-]+$/;

  const $ = (id) => document.getElementById(id);

  const ui = {
    snap: null,
    receivedAt: 0,
    nextId: 0,
    pending: new Map(),
    keys: Object.create(null),
    dirtyRev: new Map(),
    revCounter: 0,
    deadlines: new Map(),
    announced: new Set(),
    tab: 'overview',
    serviceBusy: null,
    autostartBusy: false,
    saving: false,
    diagLoaded: false,
    syncTab: 'deck',
    returnFocus: null,
    renameTarget: null,
    removeTarget: null,
    logShown: false,
    selectedUrl: '',
    qrCache: new Map(),
    updateStatus: null, updateDismissed: null, updateBusy: false, qcTab: 'deck', logLines: [],
  };

  // ---------- DOM helpers ----------

  function h(tag, props, ...children) {
    const el = document.createElement(tag);
    for (const [key, value] of Object.entries(props || {})) {
      if (value === null || value === undefined || value === false) continue;
      if (key === 'class') el.className = value;
      else if (key === 'text') el.textContent = String(value);
      else if (key === 'onclick') el.addEventListener('click', value);
      else el.setAttribute(key, value === true ? '' : String(value));
    }
    for (const child of children.flat()) {
      if (child === null || child === undefined || child === false) continue;
      el.append(child instanceof Node ? child : document.createTextNode(String(child)));
    }
    return el;
  }

  function icon(name, cls) {
    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('class', 'icon' + (cls ? ' ' + cls : ''));
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('focusable', 'false');
    const use = document.createElementNS(SVG_NS, 'use');
    use.setAttribute('href', '#i-' + name);
    svg.append(use);
    return svg;
  }

  function setText(id, text) {
    const el = $(id);
    if (el && el.textContent !== text) el.textContent = text;
  }

  function show(id, visible) {
    const el = $(id);
    if (el) el.hidden = !visible;
  }

  // Replaces a container's children when `key` changed, keeping keyboard focus on the element with the same data-fk.
  function rebuild(container, key, build) {
    if (ui.keys[container.id] === key) return false;
    ui.keys[container.id] = key;
    const active = document.activeElement;
    const fk = active && container.contains(active) && active.dataset ? active.dataset.fk : null;
    container.replaceChildren(...build());
    if (fk) {
      const again = Array.from(container.querySelectorAll('[data-fk]')).find((el) => el.dataset.fk === fk);
      if (again) again.focus();
    }
    return true;
  }

  function announce(text) {
    const region = $('announcer');
    region.textContent = '';
    window.setTimeout(() => { region.textContent = text; }, 50);
  }

  function showError(text) {
    setText('error-text', sentence(text) || 'Could not complete the action. Try again.');
    show('error-banner', true);
  }

  // Errors from the app start in lower case, to read well after "…: "; on their own they start a sentence.
  function sentence(text) {
    const t = String(text || '');
    return t ? t.charAt(0).toUpperCase() + t.slice(1) : t;
  }

  function rawMessage(err) {
    return err && err.message ? err.message : String(err);
  }

  function messageOf(err) {
    return sentence(rawMessage(err));
  }

  // ---------- Formatting ----------

  function plural(n, one, many) {
    return n + ' ' + (n === 1 ? one : many);
  }

  function fmtDuration(secs) {
    if (typeof secs !== 'number' || !isFinite(secs)) return '—';
    const s = Math.max(0, Math.floor(secs));
    const d = Math.floor(s / 86400);
    const hr = Math.floor((s % 86400) / 3600);
    const m = Math.floor((s % 3600) / 60);
    if (d) return d + ' d ' + hr + ' h';
    if (hr) return hr + ' h ' + m + ' min';
    if (m) return m + ' min';
    return s + ' s';
  }

  function fmtCountdown(ms) {
    const s = Math.max(0, Math.ceil(ms / 1000));
    const m = Math.floor(s / 60);
    return m ? m + 'm ' + String(s % 60).padStart(2, '0') + 's' : s + 's';
  }

  function fmtDate(unix) {
    if (!unix) return 'an unknown date';
    return new Date(unix * 1000).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
  }

  function fmtAgo(unix) {
    if (!unix) return 'never';
    const s = Math.max(0, Date.now() / 1000 - unix);
    if (s < 90) return 'just now';
    if (s < 3600) return Math.round(s / 60) + ' min ago';
    if (s < 86400) return Math.round(s / 3600) + ' h ago';
    return Math.round(s / 86400) + ' d ago';
  }

  function fmtMbps(kbps) {
    const mbps = (Number(kbps) || 0) / 1000;
    return (mbps >= 10 || Number.isInteger(mbps) ? mbps.toFixed(0) : mbps.toFixed(1)) + ' Mbps';
  }

  function pinVisual(code) {
    return code.slice(0, 3).split('').join(' ') + '   ' + code.slice(3).split('').join(' ');
  }

  function pinSpoken(code) {
    return 'PIN ' + code.split('').join(' ');
  }

  function endpointKind(addr) {
    if (/^\[fd7a:115c:a1e0:/i.test(addr)) return 'Tailscale IPv6';
    if (addr.startsWith('[')) return 'IPv6';
    const m = /^100\.(\d+)\./.exec(addr);
    if (m && Number(m[1]) >= 64 && Number(m[1]) <= 127) return 'Tailscale';
    return 'Home network';
  }

  function connectionEndpoints(snapshot) {
    const zeroTier = new Set(snapshot.zerotier_endpoints || []);
    const advertised = (snapshot.state.runtime || {}).endpoints || [];
    return Array.from(new Set([...advertised, ...zeroTier]))
      .filter((addr) => typeof addr === 'string')
      .map((addr) => [
        addr,
        zeroTier.has(addr)
          ? (addr.startsWith('[') ? 'ZeroTier IPv6' : 'ZeroTier')
          : endpointKind(addr),
      ]);
  }

  // ---------- Talking to the app ----------

  function send(cmd, args) {
    return new Promise((resolve, reject) => {
      if (!window.ipc || typeof window.ipc.postMessage !== 'function') {
        reject(new Error('The StreamDeck app is not reachable from this page.'));
        return;
      }
      const id = ++ui.nextId;
      const timer = window.setTimeout(() => {
        ui.pending.delete(id);
        reject(new Error('The app did not answer in time. Try again.'));
      }, REQUEST_TIMEOUT_MS);
      ui.pending.set(id, { resolve, reject, timer });
      window.ipc.postMessage(JSON.stringify({ id, req: Object.assign({ cmd }, args || {}) }));
    });
  }

  function receive(msg) {
    if (!msg || typeof msg !== 'object') return;
    if (msg.type === 'snapshot') {
      onSnapshot(msg.data);
      return;
    }
    if (msg.type !== 'reply') return;
    const waiting = ui.pending.get(msg.id);
    if (!waiting) {
      if (!msg.ok && msg.error) showError(msg.error);
      return;
    }
    window.clearTimeout(waiting.timer);
    ui.pending.delete(msg.id);
    if (msg.ok) waiting.resolve(msg.data);
    else waiting.reject(new Error(String(msg.error || 'Could not complete the action. Try again.')));
  }

  Object.defineProperty(window, '__streamdeck', {
    value: Object.freeze({ receive }),
    writable: false,
    configurable: false,
  });

  async function refresh() {
    try {
      onSnapshot(await send('refresh'));
    } catch (err) {
      showError(messageOf(err));
    }
  }

  async function withBusy(button, busyLabel, task) {
    const label = button.querySelector('span') || button;
    const before = label.textContent;
    button.disabled = true;
    button.setAttribute('aria-busy', 'true');
    if (busyLabel) label.textContent = busyLabel;
    try {
      return await task();
    } finally {
      button.disabled = false;
      button.removeAttribute('aria-busy');
      label.textContent = before;
    }
  }

  async function copyText(text, button) {
    let ok = false;
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(text);
        ok = true;
      }
    } catch (err) {
      ok = false; // Falls back to the selection below.
    }
    if (!ok) {
      const holder = button.closest('dialog') || document.body;
      const area = h('textarea', { class: 'sr-only', 'aria-hidden': 'true', readonly: true, tabindex: '-1' });
      area.value = text;
      holder.append(area);
      area.select();
      try {
        ok = document.execCommand('copy');
      } catch (err) {
        ok = false;
      }
      area.remove();
      button.focus();
    }
    if (!ok) {
      showError('Could not copy to the clipboard. Select the text and copy it instead.');
      return;
    }
    const label = button.querySelector('span');
    if (label) {
      const before = label.dataset.label || label.textContent;
      label.dataset.label = before;
      label.textContent = 'Copied';
      window.setTimeout(() => { label.textContent = before; }, 1500);
    }
    announce('Copied to the clipboard');
  }

  function copyButton(text, what, fk) {
    const button = h('button', { type: 'button', class: 'btn btn-small', 'aria-label': 'Copy ' + what, 'data-fk': fk },
      icon('copy'), h('span', { text: 'Copy' }));
    button.addEventListener('click', () => copyText(text, button));
    return button;
  }

  // ---------- State ----------

  function hostStatus(s) {
    const svc = s.service || {};
    if (ui.serviceBusy) return { state: 'warn', label: ui.serviceBusy };
    if (s.host_online && !s.host_error) return { state: 'running', label: 'Running' };
    if (s.host_online) return { state: 'warn', label: 'Needs update' };
    if (s.host_error) return { state: 'warn', label: 'Not responding' };
    if (svc.running) return { state: 'warn', label: 'Starting…' };
    if (svc.systemd_available && !svc.installed) return { state: 'stopped', label: 'Not installed' };
    return { state: 'stopped', label: 'Stopped' };
  }

  function pendingPairings() {
    const rt = (ui.snap && ui.snap.state && ui.snap.state.runtime) || {};
    return (rt.pending_pairings || []).filter((p) => p && /^\d{6}$/.test(p.code) && typeof p.peer_ip === 'string');
  }

  function pairingKey(p) {
    return p.kind + '|' + p.peer_ip + '|' + p.code;
  }

  function pairingTitle(p) {
    if (p.kind === 'native') {
      const what = p.device_kind === 'steam_deck' ? 'Steam Deck' : 'A device';
      return p.device_name ? what + ' “' + p.device_name + '” wants to pair' : what + ' wants to pair';
    }
    return 'A TV or browser wants to pair';
  }

  function onSnapshot(snap) {
    if (!snap || typeof snap !== 'object' || !snap.state || !snap.state.config) return;
    ui.snap = snap;
    ui.receivedAt = Date.now();
    const live = new Set();
    for (const p of pendingPairings()) {
      const key = pairingKey(p);
      live.add(key);
      ui.deadlines.set(key, ui.receivedAt + Number(p.expires_in_secs || 0) * 1000);
    }
    for (const key of Array.from(ui.deadlines.keys())) if (!live.has(key)) ui.deadlines.delete(key);
    renderHostPill();
    renderUpdate();
    renderPairings();
    renderNavBadge();
    renderOverview();
    renderDevices();
    renderSettings();
    renderSync();
    tickCountdowns();
  }

  // ---------- Sidebar ----------

  function renderHostPill() {
    const status = hostStatus(ui.snap);
    $('host-pill').dataset.state = status.state;
    setText('host-pill-text', status.label);
  }

  function renderNavBadge() {
    const badge = $('nav-badge');
    const button = badge.closest('button');
    const rt = ui.snap.state.runtime || {};
    const waiting = pendingPairings().length;
    const streaming = (rt.deck_session ? 1 : 0) + (rt.web_session ? 1 : 0);
    if (waiting) {
      badge.hidden = false;
      badge.dataset.kind = 'pairing';
      badge.textContent = String(waiting);
      button.setAttribute('aria-label', 'Devices & Sync, ' + plural(waiting, 'pairing request', 'pairing requests') + ' waiting');
    } else if (streaming) {
      badge.hidden = false;
      badge.dataset.kind = 'streaming';
      badge.textContent = String(streaming);
      button.setAttribute('aria-label', 'Devices & Sync, ' + plural(streaming, 'device', 'devices') + ' streaming');
    } else {
      badge.hidden = true;
      button.removeAttribute('aria-label');
    }
  }

  // ---------- Pairing alerts ----------

  function pinBlock(code) {
    return h('p', { class: 'pairing-pin' },
      h('span', { 'aria-hidden': 'true', text: pinVisual(code) }),
      h('span', { class: 'sr-only', text: pinSpoken(code) }));
  }

  function buildPairingCard(p) {
    const key = pairingKey(p);
    const where = p.kind === 'native' ? 'Enter it on the device' : 'Type it in the TV or browser';
    const cancel = h('button', { type: 'button', class: 'btn', 'data-fk': 'cancel-' + key }, h('span', { text: 'Cancel request' }));
    cancel.addEventListener('click', () => cancelPairing(p, cancel));
    return h('section', { class: 'pairing', 'aria-label': pairingTitle(p) },
      icon(p.kind === 'native' ? 'deck' : 'tv', 'pairing-icon'),
      h('div', { class: 'pairing-who' },
        h('p', { class: 'pairing-title', text: pairingTitle(p) }),
        h('p', { class: 'pairing-meta', text: 'From ' + p.peer_ip + ' · ' + where + ':' }),
        pinBlock(p.code)),
      h('div', { class: 'pairing-side' },
        h('p', { class: 'pairing-expiry', 'data-expiry': key }),
        cancel));
  }

  async function cancelPairing(p, button) {
    try {
      await withBusy(button, 'Cancelling…', () => send('cancel_pairing', { kind: p.kind, peer_ip: p.peer_ip }));
      announce('Pairing request cancelled');
      refresh();
    } catch (err) {
      showError(messageOf(err));
    }
  }

  function renderPairings() {
    const list = pendingPairings();
    rebuild($('pairing-alerts'), list.map(pairingKey).join(','), () => list.map(buildPairingCard));
    const live = new Set(list.map(pairingKey));
    for (const key of Array.from(ui.announced)) if (!live.has(key)) ui.announced.delete(key);
    for (const p of list) {
      const key = pairingKey(p);
      if (!ui.announced.has(key)) {
        ui.announced.add(key);
        announce(pairingTitle(p) + ' from ' + p.peer_ip + '. ' + pinSpoken(p.code) + '.');
      }
    }
  }

  function tickCountdowns() {
    const now = Date.now();
    for (const el of document.querySelectorAll('[data-expiry]')) {
      const deadline = ui.deadlines.get(el.dataset.expiry);
      const text = deadline === undefined || deadline <= now ? 'Expired' : 'Expires in ' + fmtCountdown(deadline - now);
      if (el.textContent !== text) el.textContent = text;
    }
  }

  // ---------- Overview ----------

  function renderOverview() {
    const s = ui.snap;
    const st = s.state;
    const rt = st.runtime || {};
    const svc = s.service || {};
    const status = hostStatus(s);
    $('host-badge').dataset.state = status.state;
    setText('host-badge', status.label);
    setText('ov-name', st.effective_host_name || '—');
    setText('ov-uptime', s.host_online ? fmtDuration(st.uptime_secs) : '—');
    let display = '—';
    if (s.host_online && !s.host_error) display = rt.virtual_fallback_active ? 'Virtual display (monitors off)' : (rt.active_monitor || 'Main monitor');
    setText('ov-display', display);
    setText('ov-version', st.version || '—');

    let note = '';
    if (svc.error) note = svc.error;
    else if (!svc.installed) note = 'The host service is not installed yet. Run scripts/host-autostart.sh once from the StreamDeck folder.';
    else if (s.host_error) note = sentence(s.host_error) + '.';
    else if (s.host_online && !svc.running) note = 'The host runs outside systemd. Stop it where it was started.';
    setText('host-note', note);
    show('host-note', Boolean(note));

    const busy = Boolean(ui.serviceBusy);
    $('btn-start').disabled = busy || !svc.installed || svc.running;
    $('btn-stop').disabled = busy || !svc.installed || !svc.running;
    $('btn-restart').disabled = busy || !svc.installed || !svc.running;
    for (const id of ['sw-autostart-ov', 'sw-autostart']) {
      const sw = $(id);
      if (!ui.autostartBusy) sw.checked = Boolean(svc.autostart);
      sw.disabled = ui.autostartBusy || !svc.installed;
    }
    renderStreams(rt);
    renderQuickConnect(s);
  }

  function streamCard(kind, name, peer, started, fk) {
    const disconnect = h('button', { type: 'button', class: 'btn btn-small', 'data-fk': fk, 'aria-label': 'Disconnect ' + name },
      h('span', { text: 'Disconnect' }));
    disconnect.addEventListener('click', async () => {
      try {
        await withBusy(disconnect, 'Disconnecting…', () => send('disconnect_session', { target: kind }));
        announce(name + ' disconnected');
        refresh();
      } catch (err) {
        showError(messageOf(err));
      }
    });
    return h('div', { class: 'stream' },
      icon(kind === 'deck' ? 'deck' : 'tv', 'stream-icon'),
      h('div', {},
        h('p', { class: 'stream-name', text: name }),
        kind === 'deck' && h('p', { id: 'deck-isolation', class: 'stream-stats stream-name', role: 'status', hidden: true }),
        h('p', { class: 'stream-stats telemetry', 'data-stat': kind }),
        kind === 'deck' && h('p', { id: 'deck-version', class: 'stream-version' }),
        h('p', { class: 'stream-stats', text: 'From ' + peer + (started ? ' · since ' + new Date(started * 1000).toLocaleTimeString() : '') })),
      disconnect);
  }

  function isolationStatus(deck) {
    if (deck.capture_mode !== 'isolated_app') return '';
    if (deck.window_attached === false) return 'Waiting for game window';
    if (deck.audio_isolated === false) return 'Audio muted (isolated sink unavailable)';
    const app = deck.app_name || 'Game';
    if (deck.window_attached === true && deck.audio_isolated === true) return 'Isolated: ' + app + ' · Audio isolated';
    return 'App capture: ' + app;
  }

  function renderStreams(rt) {
    const deck = rt.deck_session;
    const web = rt.web_session;
    const key = JSON.stringify([deck && [deck.device_id, deck.device_name, deck.peer, deck.started_at_unix],
      web && [web.client_id, web.client_name, web.peer, web.started_at_unix]]);
    rebuild($('streams'), key, () => {
      const cards = [];
      if (deck) cards.push(streamCard('deck', deck.device_name || 'Steam Deck', deck.peer, deck.started_at_unix, 'disconnect-deck'));
      if (web) cards.push(streamCard('browser', web.client_name || 'Browser', web.peer, web.started_at_unix, 'disconnect-browser'));
      if (!cards.length) {
        cards.push(h('div', { class: 'empty' },
          h('p', { class: 'empty-title', text: 'No active streams' }),
          h('p', { text: 'Ready for your Steam Deck or TV.' })));
      }
      return cards;
    });
    for (const [kind, session] of [['deck', deck], ['browser', web]]) {
      const stats = document.querySelector('[data-stat="' + kind + '"]');
      if (!stats || !session) continue;
      const target = kind === 'deck' ? session.bitrate_kbps : session.kbps;
      const applied = session.applied_kbps;
      const bitrate = applied != null && target != null && applied < target
        ? fmtMbps(applied) + ' (auto of ' + fmtMbps(target) + ')' : target != null ? fmtMbps(target) : '';
      const chips = [session.width && session.height ? session.width + ' × ' + session.height + (session.fps ? ' · ' + session.fps + ' fps' : '') : '',
        session.codec ? String(session.codec).toUpperCase() : '', bitrate,
        session.rtt_ms != null ? Number(session.rtt_ms).toFixed(1) + ' ms RTT' : '',
        session.loss_pct != null ? Number(session.loss_pct).toFixed(1) + '% loss' : ''];
      stats.replaceChildren(...chips.filter(Boolean).map((text) => h('span', { class: 'tag', text })));
    }
    if (deck) {
      const isolation = isolationStatus(deck);
      setText('deck-isolation', isolation);
      show('deck-isolation', Boolean(isolation));
      const version = $('deck-version');
      const hostVersion = ui.snap.state.version;
      version.replaceChildren(...(deck.client_version ? [h('span', { class: 'tag', text: 'Client v' + deck.client_version }),
        hostVersion && deck.client_version !== hostVersion ? h('span', { class: 'tag tag-warn', text: 'Client update available' }) : null].filter(Boolean) : []));
    }
  }

  function endpointItems(endpoints, prefix) {
    if (!endpoints.length) return [h('li', { class: 'help', text: 'No network address found. Is this PC connected?' })];
    return endpoints.map(([addr, kind]) => h('li', { class: 'endpoint' },
      h('span', { class: 'tag' + (kind === 'Home network' ? ' tag-ok' : ''), text: kind }),
      h('code', { text: addr }),
      copyButton(addr, 'address ' + addr, prefix + addr)));
  }

  function setQr(img, svg) {
    const ok = typeof svg === 'string' && svg.startsWith('<svg ');
    const src = ok ? 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(svg) : '';
    if (img.dataset.src !== src) {
      img.dataset.src = src;
      if (ok) img.src = src;
      else img.removeAttribute('src');
    }
    img.hidden = !ok;
  }

  function webNote(s) {
    const st = s.state;
    const rt = st.runtime || {};
    if (!st.config.web_enabled) return 'Browser / TV streaming is turned off. Turn it on in Settings.';
    if (!s.host_online) return 'The link works while the host is running.';
    if (!rt.web_running) return 'The browser server is not running. Restart the host, or check the web port in Settings.';
    return '';
  }

  function urlLabel(url, s) {
    if (url.includes('://[')) return 'IPv6';
    const host = (url.split('://')[1] || '').split(':')[0];
    if ((s.zerotier_endpoints || []).some((e) => e.startsWith(host + ':'))) return 'ZeroTier';
    if (/^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(host)) return 'Tailscale';
    return 'Home';
  }

  function activeWebUrl(s) {
    const urls = s.web_urls || [];
    if (!urls.length) return '';
    return urls.includes(ui.selectedUrl) ? ui.selectedUrl : urls[0];
  }

  function activeQrSvg(s, url) {
    if (!url) return null;
    if (ui.qrCache.has(url)) return ui.qrCache.get(url);
    return url === (s.web_urls || [])[0] ? s.qr_svg : null;
  }

  async function selectWebUrl(url) {
    ui.selectedUrl = url;
    if (ui.snap) {
      renderQuickConnect(ui.snap);
      if ($('dlg-sync').open) renderSync();
    }
    if (!ui.qrCache.has(url)) {
      try {
        const res = await send('qr', { url });
        if (res && typeof res.svg === 'string') {
          ui.qrCache.set(url, res.svg);
          if (ui.snap) {
            renderQuickConnect(ui.snap);
            if ($('dlg-sync').open) renderSync();
          }
        }
      } catch (_err) {
        // Fallback leaves the previously displayed QR hidden when unavailable.
      }
    }
  }

  function renderUrlSwitcher(container, s, current) {
    const urls = s.web_urls || [];
    const showSwitcher = urls.length > 1;
    show(container.id, showSwitcher);
    if (!showSwitcher) return;
    rebuild(container, JSON.stringify([urls, current]), () =>
      urls.map((u) => h('button', {
        type: 'button',
        class: 'url-pill',
        'aria-pressed': String(u === current),
        text: urlLabel(u, s),
        onclick: () => selectWebUrl(u),
      })));
  }

  function buildFriendInvite(s) {
    const name = s.state.effective_host_name || 'this PC';
    const remote = connectionEndpoints(s).filter(([, kind]) => kind !== 'Home network');
    const lines = [
      'StreamDeck Invite — ' + name,
      '',
      '1. Install/open StreamDeck Client (pair-on-client, no password or key needed).',
      '2. Choose "Enter Address" and type one of these addresses:',
    ];
    if (remote.length) {
      for (const [addr, kind] of remote) lines.push('   - ' + kind + ': ' + addr);
    } else {
      lines.push('   - Connect Tailscale or ZeroTier on both PCs first.');
    }
    lines.push('3. Enter the 6-digit PIN shown on ' + name + '.');
    return lines.join('\n');
  }

  function renderQuickConnect(s) {
    const st = s.state;
    const caps = s.capabilities || { browser_client: true, virtual_display: true };
    const vpn = Array.isArray(s.vpn_interfaces) ? s.vpn_interfaces : [];
    show('vpn-banner', vpn.length > 0);
    if (vpn.length > 0) {
      setText('vpn-banner-text',
        'Active VPN (' + vpn.join(', ') + '). Enable Local network sharing for home streaming, or use Tailscale / ZeroTier for away-from-home play.');
    }
    show('qc-web-section', caps.browser_client && ui.qcTab !== 'deck');
    show('qc-qr-box', caps.browser_client && ui.qcTab !== 'deck');
    show('qc-native', ui.qcTab === 'deck');
    setText('qc-steps', ui.qcTab === 'deck' ? 'Open the StreamDeck client, enter an address below, then enter the pairing PIN shown on this PC.' : ui.qcTab === 'phone' ? 'Scan the QR code or open the link on your phone or tablet, then enter the pairing PIN.' : 'Open the link in your TV or browser, then enter the pairing PIN.');
    setText('qc-qr-caption', ui.qcTab === 'phone' ? 'Scan with your phone or tablet.' : 'Scan or enter the link on your TV or browser.');
    show('sync-tab-tv', caps.browser_client);
    show('set-group-web', caps.browser_client);
    show('set-virtual-row', caps.virtual_display);
    show('set-virtual-size-row', caps.virtual_display);

    setText('qc-name', st.effective_host_name || '—');
    const endpoints = connectionEndpoints(s);
    rebuild($('qc-endpoints'), JSON.stringify(endpoints), () => endpointItems(endpoints, 'qc-copy-'));
    const url = activeWebUrl(s);
    renderUrlSwitcher($('qc-url-switcher'), s, url);
    setText('qc-url', url || 'No address found');
    $('btn-copy-url').disabled = !url;
    const note = webNote(s);
    setText('qc-web-note', note);
    show('qc-web-note', Boolean(note));
    setQr($('qc-qr'), activeQrSvg(s, url));
  }

  async function serviceAction(action, button) {
    const words = { start: ['Starting…', 'Host started'], stop: ['Stopping…', 'Host stopped'], restart: ['Restarting…', 'Host restarted'] };
    ui.serviceBusy = words[action][0];
    renderOverview();
    renderHostPill();
    try {
      await withBusy(button, words[action][0], () => send('service', { action }));
      announce(words[action][1]);
      if (action === 'restart') show('restart-banner', false);
    } catch (err) {
      showError(messageOf(err));
    } finally {
      ui.serviceBusy = null;
      await refresh();
    }
  }

  async function setAutostart(enabled, source) {
    ui.autostartBusy = true;
    for (const id of ['sw-autostart-ov', 'sw-autostart']) {
      $(id).checked = enabled;
      $(id).disabled = true;
    }
    try {
      await send('set_autostart', { enabled });
      announce(enabled ? 'The host now starts on login' : 'The host no longer starts on login');
    } catch (err) {
      source.checked = !enabled;
      showError(messageOf(err));
    } finally {
      ui.autostartBusy = false;
      await refresh();
    }
  }

  // ---------- Devices ----------

  function deviceRows(s) {
    const native = ((s.devices && s.devices.native) || []).map((d) => ({
      kind: 'native', id: d.id, name: d.name, type: d.kind, paired: d.paired_at, seen: d.last_seen_at,
      addr: d.last_addr, connected: Boolean(d.connected),
    }));
    const browser = ((s.devices && s.devices.browser) || []).map((d) => ({
      kind: 'browser', id: d.id, name: d.name, type: 'browser', paired: d.paired_at, connected: Boolean(d.connected),
    }));
    return native.concat(browser);
  }

  const TYPE_LABEL = { steam_deck: 'Steam Deck', desktop: 'PC client', other: 'Other device', browser: 'TV / browser' };
  const TYPE_ICON = { steam_deck: 'deck', desktop: 'desktop', other: 'desktop', browser: 'tv' };

  function deviceIcon(d) {
    const value = (d.type + ' ' + d.name).toLowerCase();
    if (/steam[_ ]?deck/.test(value)) return 'deck';
    if (/ipad|tablet/.test(value)) return 'tablet';
    if (/iphone|android|phone/.test(value)) return 'phone';
    if (/tv|webos|tizen|fire|chromecast/.test(value)) return 'tv';
    if (/windows|mac|linux|desktop|\bpc\b/.test(value)) return 'desktop';
    return TYPE_ICON[d.type] || 'desktop';
  }

  function buildDeviceRow(d) {
    const fk = d.kind + '-' + d.id;
    const rename = h('button', { type: 'button', class: 'btn btn-small', 'data-fk': 'rename-' + fk, 'aria-label': 'Rename ' + d.name },
      h('span', { text: 'Rename' }));
    rename.addEventListener('click', () => openRename(d, rename));
    const remove = h('button', { type: 'button', class: 'btn btn-small btn-ghost', 'data-fk': 'remove-' + fk, 'aria-label': 'Remove ' + d.name },
      h('span', { text: 'Remove' }));
    remove.addEventListener('click', () => openRemove(d, remove));
    const meta = ['Paired ' + fmtDate(d.paired)];
    if (d.kind === 'native') meta.push('last seen ' + fmtAgo(d.seen));
    if (d.addr) meta.push(d.addr);
    return h('li', { class: 'device' },
      icon(deviceIcon(d), 'device-icon'),
      h('div', { class: 'device-main' },
        h('div', { class: 'device-name-row' },
          h('h3', { class: 'device-name', text: d.name }),
          h('span', { class: 'tag', text: TYPE_LABEL[d.type] || 'Device' }),
          d.connected ? h('span', { class: 'pill-live', text: 'Streaming' }) : null),
        h('p', { class: 'device-meta', text: meta.join(' · ') })),
      h('div', { class: 'device-actions' }, rename, remove));
  }

  function renderDevices() {
    const s = ui.snap;
    const rows = deviceRows(s);
    setText('paired-count', rows.length ? plural(rows.length, 'device', 'devices') : '');
    setText('devices-error', s.devices_error ? 'Could not read the paired devices: ' + s.devices_error : '');
    show('devices-error', Boolean(s.devices_error));
    show('devices-empty', !rows.length && !s.devices_error);
    // The minute is part of the key so "last seen" stays current.
    const key = JSON.stringify(rows) + Math.floor(Date.now() / 60000);
    rebuild($('device-list'), key, () => rows.map(buildDeviceRow));
  }

  // ---------- Dialogs ----------

  function openDialog(dialog, opener, focusEl) {
    ui.returnFocus = opener ? { el: opener, fk: opener.dataset ? opener.dataset.fk : null } : null;
    dialog.showModal();
    if (focusEl) focusEl.focus();
  }

  function restoreFocus() {
    const target = ui.returnFocus;
    ui.returnFocus = null;
    if (!target) return;
    let el = target.el;
    if (!document.contains(el) && target.fk) {
      el = Array.from(document.querySelectorAll('[data-fk]')).find((e) => e.dataset.fk === target.fk);
    }
    if (el && document.contains(el)) el.focus();
  }

  function nameProblem(name, kind) {
    const n = name.trim();
    if (!n) return 'Enter a name.';
    if (Array.from(n).length > MAX_NAME_CHARS) return 'Use at most 48 characters.';
    if (CONTROL_CHARS.test(n)) return 'Use letters, numbers and punctuation only.';
    if (kind === 'browser' && !BROWSER_NAME.test(n)) return 'TV and browser names may use letters, numbers, spaces and . _ - ( ) only.';
    return '';
  }

  function setFieldError(input, errId, text) {
    setText(errId, text);
    show(errId, Boolean(text));
    if (text) input.setAttribute('aria-invalid', 'true');
    else input.removeAttribute('aria-invalid');
  }

  function openRename(d, opener) {
    ui.renameTarget = d;
    const input = $('rename-input');
    input.value = d.name;
    setFieldError(input, 'rename-err', '');
    setText('rename-title', 'Rename ' + d.name);
    openDialog($('dlg-rename'), opener, input);
    input.select();
  }

  async function submitRename(event) {
    event.preventDefault();
    const d = ui.renameTarget;
    const input = $('rename-input');
    if (!d) return;
    const problem = nameProblem(input.value, d.kind);
    setFieldError(input, 'rename-err', problem);
    if (problem) {
      input.focus();
      return;
    }
    const name = input.value.trim();
    try {
      const result = await withBusy($('btn-rename-save'), 'Saving…', () => send('rename_device', { kind: d.kind, id: d.id, name }));
      $('dlg-rename').close();
      announce(result && result.renamed ? 'Renamed to ' + name : 'That device is no longer paired');
      refresh();
    } catch (err) {
      setFieldError(input, 'rename-err', messageOf(err));
      input.focus();
    }
  }

  function openRemove(d, opener) {
    ui.removeTarget = d;
    setText('confirm-title', 'Remove ' + d.name + '?');
    setText('confirm-text', '“' + d.name + '” loses access to this PC at once, and its stream ends if it is streaming now. ' +
      'To stream again, it has to pair again.');
    show('confirm-err', false);
    openDialog($('dlg-confirm'), opener, $('btn-confirm-cancel'));
  }

  async function confirmRemove() {
    const d = ui.removeTarget;
    if (!d) return;
    try {
      const result = await withBusy($('btn-confirm-ok'), 'Removing…', () => send('remove_device', { kind: d.kind, id: d.id }));
      ui.returnFocus = { el: $('btn-sync'), fk: null };
      $('dlg-confirm').close();
      announce(result && result.removed ? d.name + ' removed' : 'That device was already removed');
      refresh();
    } catch (err) {
      setText('confirm-err', messageOf(err));
      show('confirm-err', true);
    }
  }

  // ---------- Sync dialog ----------

  function selectSyncTab(which, focus) {
    ui.syncTab = which;
    for (const [tab, panel, name] of [['sync-tab-deck', 'sync-panel-deck', 'deck'], ['sync-tab-tv', 'sync-panel-tv', 'tv']]) {
      const selected = name === which;
      $(tab).setAttribute('aria-selected', String(selected));
      $(tab).tabIndex = selected ? 0 : -1;
      $(panel).hidden = !selected;
      if (selected && focus) $(tab).focus();
    }
  }

  function watcher(container, kind) {
    const list = pendingPairings().filter((p) => p.kind === kind);
    container.dataset.live = String(list.length > 0);
    rebuild(container, list.map(pairingKey).join(',') || 'none', () => {
      if (!list.length) {
        const who = kind === 'native' ? 'your Deck' : 'the TV or browser';
        return [h('p', { text: 'Waiting for ' + who + '… Its PIN shows up here as soon as it asks to pair.' })];
      }
      return list.map((p) => h('div', {},
        h('p', { class: 'pairing-title', text: pairingTitle(p) + ' (' + p.peer_ip + ')' }),
        pinBlock(p.code),
        h('p', { class: 'pairing-expiry', 'data-expiry': pairingKey(p) })));
    });
  }

  function renderSync() {
    if (!ui.snap) return;
    const s = ui.snap;
    setText('sync-host-name', s.state.effective_host_name || 'this PC');
    const endpoints = connectionEndpoints(s);
    rebuild($('sync-deck-addrs'), JSON.stringify(endpoints), () => endpointItems(endpoints, 'sync-copy-'));
    const url = activeWebUrl(s);
    renderUrlSwitcher($('sync-url-switcher'), s, url);
    setText('sync-url', url || 'No address found');
    $('btn-copy-sync-url').disabled = !url;
    const note = webNote(s);
    setText('sync-web-note', note);
    show('sync-web-note', Boolean(note));
    setQr($('sync-qr'), activeQrSvg(s, url));
    watcher($('sync-deck-watch'), 'native');
    watcher($('sync-tv-watch'), 'browser');
  }

  // ---------- Settings ----------

  const FIELD_LABEL = {
    host_name: 'Host name', discoverable: 'LAN auto-discovery', monitor: 'Preferred monitor',
    virtual_display: 'Monitors-off streaming', virtual_size: 'Virtual display resolution', codec: 'Preferred codec',
    max_bitrate_kbps: 'Maximum bitrate', min_bitrate_kbps: 'Minimum bitrate', web_enabled: 'Browser / TV streaming',
    auto_update: 'Automatic updates', web_port: 'Web port', audio_enabled: 'Stream PC audio', input_enabled: 'Remote controller, mouse and keyboard',
  };

  function fieldEl(field) {
    return document.querySelector('[data-field="' + field + '"]') || (field === 'host_name' ? $('set-host-name') : null);
  }

  function clampMbps(kbps, el) {
    const v = (Number(kbps) || 0) / 1000;
    return Math.min(Number(el.max), Math.max(Number(el.min), v));
  }

  // The form's value of `field`, in the host's terms.
  function readField(field) {
    const el = fieldEl(field);
    switch (field) {
      case 'host_name': return el.value.trim();
      case 'auto_update': case 'discoverable': case 'virtual_display': case 'web_enabled': case 'audio_enabled': case 'input_enabled':
        return el.checked;
      case 'virtual_size': return el.value.split('x').map(Number);
      case 'max_bitrate_kbps': case 'min_bitrate_kbps': return Number(el.value) * 1000;
      case 'web_port': return Number(el.value);
      default: return el.value;
    }
  }

  function configValue(config, field) {
    switch (field) {
      case 'host_name': return config.host_name || '';
      case 'monitor': return config.monitor || '';
      default: return config[field];
    }
  }

  function sameValue(a, b) {
    return JSON.stringify(a) === JSON.stringify(b);
  }

  function setOptions(select, options, value) {
    const key = JSON.stringify(options);
    if (select.dataset.options !== key) {
      select.dataset.options = key;
      select.replaceChildren(...options.map(([v, label]) => h('option', { value: v, text: label })));
    }
    select.value = value;
  }

  function populateSettings() {
    const s = ui.snap;
    const c = s.state.config;
    const rt = s.state.runtime || {};
    if (!ui.dirtyRev.has('host_name')) $('set-host-name').value = c.host_name || '';
    $('set-host-name').placeholder = s.state.effective_host_name || '';
    for (const field of ['discoverable', 'virtual_display', 'web_enabled', 'audio_enabled', 'input_enabled', 'auto_update']) {
      if (!ui.dirtyRev.has(field)) fieldEl(field).checked = Boolean(c[field]);
    }
    const monitors = (rt.monitors || []).filter((m) => typeof m === 'string');
    if (c.monitor && !monitors.includes(c.monitor)) monitors.push(c.monitor);
    if (!ui.dirtyRev.has('monitor')) setOptions($('set-monitor'), [['', 'Auto (main monitor)']].concat(monitors.map((m) => [m, m])), c.monitor || '');
    const size = c.virtual_size[0] + 'x' + c.virtual_size[1];
    const presets = [['1280x800', '1280 × 800 (Steam Deck)'], ['1920x1080', '1920 × 1080'], ['1920x1200', '1920 × 1200'], ['2560x1440', '2560 × 1440'], ['3840x2160', '3840 × 2160 (4K TV)']];
    if (!presets.some(([v]) => v === size)) presets.push([size, c.virtual_size[0] + ' × ' + c.virtual_size[1] + ' (custom)']);
    if (!ui.dirtyRev.has('virtual_size')) setOptions($('set-virtual-size'), presets, size);
    if (!ui.dirtyRev.has('codec')) $('set-codec').value = c.codec;
    if (!ui.dirtyRev.has('max_bitrate_kbps')) $('set-max-bitrate').value = String(clampMbps(c.max_bitrate_kbps, $('set-max-bitrate')));
    if (!ui.dirtyRev.has('min_bitrate_kbps')) $('set-min-bitrate').value = String(clampMbps(c.min_bitrate_kbps, $('set-min-bitrate')));
    if (!ui.dirtyRev.has('web_port')) $('set-web-port').value = String(c.web_port);
    updateOutputs();
    validateSettings();
    updateSaveBar();
  }

  function updateOutputs() {
    const c = ui.snap ? ui.snap.state.config : null;
    for (const [field, out] of [['max_bitrate_kbps', 'out-max-bitrate'], ['min_bitrate_kbps', 'out-min-bitrate']]) {
      // Untouched, a value outside the slider's range is shown as it is, not as where the slider stops.
      const kbps = !ui.dirtyRev.has(field) && c ? c[field] : readField(field);
      setText(out, fmtMbps(kbps));
    }
  }

  function settingsPatch() {
    const c = ui.snap.state.config;
    const patch = {};
    for (const field of ui.dirtyRev.keys()) {
      const value = readField(field);
      if (!sameValue(value, configValue(c, field))) patch[field] = value;
    }
    return patch;
  }

  function validateSettings() {
    let firstBad = null;
    const name = $('set-host-name');
    const n = name.value.trim();
    let problem = '';
    if (Array.from(n).length > MAX_NAME_CHARS) problem = 'Use at most 48 characters.';
    else if (CONTROL_CHARS.test(n)) problem = 'Use letters, numbers and punctuation only.';
    setFieldError(name, 'set-host-name-err', problem);
    if (problem) firstBad = firstBad || name;

    const port = $('set-web-port');
    const p = Number(port.value);
    problem = Number.isInteger(p) && p >= 1024 && p <= 65535 ? '' : 'Enter a port from 1024 to 65535.';
    setFieldError(port, 'set-web-port-err', problem);
    if (problem) firstBad = firstBad || port;

    const c = ui.snap ? ui.snap.state.config : {};
    const max = ui.dirtyRev.has('max_bitrate_kbps') ? readField('max_bitrate_kbps') : c.max_bitrate_kbps;
    const min = ui.dirtyRev.has('min_bitrate_kbps') ? readField('min_bitrate_kbps') : c.min_bitrate_kbps;
    problem = min > max ? 'The minimum bitrate cannot be higher than the maximum.' : '';
    setFieldError($('set-min-bitrate'), 'set-bitrate-err', problem);
    if (problem) firstBad = firstBad || $('set-min-bitrate');
    return firstBad;
  }

  function updateSaveBar() {
    if (!ui.snap) return;
    const changed = Object.keys(settingsPatch()).length;
    show('save-bar', changed > 0 || ui.saving);
    $('btn-save').disabled = ui.saving || !changed;
    setText('save-status', (ui.saving ? 'Saving… ' : '') + (changed ? plural(changed, 'unsaved change', 'unsaved changes') + '.' : ''));
  }

  function renderSettings() {
    const s = ui.snap;
    let sub = 'The host is not running: changes are saved to host.conf and apply when it starts.';
    if (s.host_online && s.host_error) sub = 'The running host cannot take changes from this app until it is updated (see Overview).';
    else if (s.host_online) sub = 'Changes are saved to the running host.';
    setText('settings-sub', sub);
    const key = JSON.stringify([s.state.config, (s.state.runtime || {}).monitors, s.state.effective_host_name]);
    if (ui.keys.settings !== key) {
      ui.keys.settings = key;
      populateSettings();
    } else {
      updateSaveBar();
    }
  }

  function onSettingsInput(event) {
    const field = event.target && event.target.dataset ? event.target.dataset.field || (event.target.id === 'set-host-name' ? 'host_name' : null) : null;
    if (!field || !ui.snap) return;
    ui.revCounter += 1;
    ui.dirtyRev.set(field, ui.revCounter);
    updateOutputs();
    updateSaveBar();
  }

  async function saveSettings(event) {
    event.preventDefault();
    if (!ui.snap || ui.saving) return;
    const bad = validateSettings();
    if (bad) {
      bad.focus();
      return;
    }
    const patch = settingsPatch();
    if (!Object.keys(patch).length) return;
    const submitted = new Map();
    for (const k of Object.keys(patch)) submitted.set(k, ui.dirtyRev.get(k));
    ui.saving = true;
    updateSaveBar();
    try {
      const outcome = await send('update_config', { patch });
      for (const [k, rev] of submitted) {
        if (ui.dirtyRev.get(k) === rev) ui.dirtyRev.delete(k);
      }
      ui.keys.settings = null;
      const restart = (outcome.restart_required_fields || []).map((f) => FIELD_LABEL[f] || f);
      const cli = (outcome.cli_overridden_fields || []).map((f) => FIELD_LABEL[f] || f);
      if (restart.length) {
        setText('restart-text', 'Saved. ' + restart.join(', ') + (restart.length === 1 ? ' takes' : ' take') + ' effect after the host restarts.');
        setText('cli-text', cli.length ? 'For this run, the host\'s command line overrides: ' + cli.join(', ') + '.' : '');
        show('cli-text', cli.length > 0);
        show('restart-banner', true);
      } else if (cli.length) {
        setText('restart-text', 'Saved, but for this run the host\'s command line overrides: ' + cli.join(', ') + '.');
        show('cli-text', false);
        show('restart-banner', true);
      }
      announce(outcome.host_online ? 'Settings saved' : 'Settings saved. They apply when the host starts.');
    } catch (err) {
      showError('Settings were not saved: ' + rawMessage(err));
    } finally {
      ui.saving = false;
      await refresh();
      updateSaveBar();
    }
  }

  function discardSettings() {
    ui.dirtyRev.clear();
    ui.keys.settings = null;
    if (ui.snap) renderSettings();
    announce('Changes discarded');
  }

  // ---------- Diagnostics ----------

  const STATUS = {
    pass: ['check', 'Passed'], warn: ['warn', 'Needs attention'], fail: ['fail', 'Problem'], info: ['info', 'Info'],
  };

  function buildCheck(c) {
    const [iconName, word] = STATUS[c.status] || STATUS.info;
    return h('li', { class: 'check', 'data-status': c.status },
      icon(iconName, 'check-icon'),
      h('div', { class: 'check-body' },
        h('p', { class: 'check-state', text: word }),
        h('h3', { class: 'check-title', text: c.title }),
        h('p', { class: 'check-detail', text: sentence(c.detail) }),
        c.hint ? h('p', { class: 'check-hint', text: c.hint }) : null,
        c.command ? h('div', { class: 'cmd-row' },
          h('code', { class: 'cmd', text: c.command }),
          copyButton(c.command, 'command for ' + c.title, 'cmd-' + c.id)) : null));
  }

  async function runChecks() {
    ui.diagLoaded = true;
    setText('checks-status', 'Checking this PC…');
    try {
      const result = await withBusy($('btn-run-checks'), 'Checking…', () => send('diagnostics'));
      const checks = Array.isArray(result.checks) ? result.checks : [];
      rebuild($('check-list'), JSON.stringify(checks), () => checks.map(buildCheck));
      const sum = result.summary || {};
      const parts = [plural(sum.pass || 0, 'check passed', 'checks passed')];
      if (sum.warn) parts.push(plural(sum.warn, 'needs attention', 'need attention'));
      if (sum.fail) parts.push(plural(sum.fail, 'problem', 'problems'));
      setText('checks-status', parts.join(', ') + '.');
    } catch (err) {
      setText('checks-status', 'The checks could not run: ' + rawMessage(err));
    }
  }

  function renderLogs() {
    const view = $('log-view');
    const atBottom = view.scrollHeight - view.scrollTop - view.clientHeight < 24;
    const query = $('log-filter').value.toLocaleLowerCase();
    const lines = ui.logLines.filter((line) => String(line).toLocaleLowerCase().includes(query));
    view.textContent = lines.length ? lines.join('\n') : (ui.logLines.length ? 'No matching log lines.' : 'The host has not written a log yet.');
    setText('log-filter-status', plural(lines.length, 'matching line', 'matching lines') + '.');
    if (atBottom || !ui.logShown) view.scrollTop = view.scrollHeight;
    ui.logShown = true;
  }

  async function loadLogs() {
    try {
      const result = await send('logs', { lines: Number($('log-lines').value) || 200 });
      ui.logLines = Array.isArray(result.lines) ? result.lines : [];
      renderLogs();
      setText('log-path', result.path ? 'From ' + result.path : '');
    } catch (err) {
      $('log-view').textContent = 'Could not read the log: ' + rawMessage(err);
      setText('log-filter-status', '');
    }
  }

  function updateView() {
    const runtime = ui.snap && ui.snap.state.runtime;
    return (ui.snap && ui.snap.host_online && runtime && runtime.update) || ui.updateStatus || (runtime && runtime.update) || null;
  }

  function renderUpdate() {
    const status = updateView();
    const state = String(status && status.state || '').toLowerCase();
    const progressing = /download|ready|restart|install|apply/.test(state);
    const available = Boolean(status && (status.update_available || progressing));
    const versionKey = status && (status.latest_version || status.current_version || 'update');
    show('update-banner', available && ui.updateDismissed !== versionKey);
    setText('update-banner-title', /ready|restart/.test(state) ? 'Update ready — restarting…' : /download|install|apply/.test(state) ? 'Downloading update…' : 'Update available: v' + (status && status.current_version || '—') + ' → v' + (status && status.latest_version || '—'));
    setText('update-banner-notes', status && status.release_notes || '');
    $('btn-update-now').disabled = ui.updateBusy || progressing;
    $('btn-settings-update').disabled = ui.updateBusy || progressing;
    show('btn-settings-update', Boolean(status && status.update_available));
    setText('update-current', status && status.current_version || (ui.snap && ui.snap.state.version) || '—');
    setText('update-latest', status && status.latest_version ? (status.update_available ? status.latest_version : 'Up to date (' + status.latest_version + ')') : 'Not checked yet');
    setText('update-ota', status && status.ota_client_ready ? 'Client OTA ready' : 'No client binary staged');
    $('update-ota').classList.toggle('tag-ok', Boolean(status && status.ota_client_ready));
    setText('update-settings-status', status && status.error ? status.error : progressing ? (/ready|restart/.test(state) ? 'Update ready — restarting…' : 'Downloading update…') : status && status.last_checked_unix ? 'Last checked ' + fmtAgo(status.last_checked_unix) + '.' : '');
  }

  async function updateAction(command) {
    if (ui.updateBusy) return;
    ui.updateBusy = true;
    renderUpdate();
    setText('update-settings-status', command === 'check_update' ? 'Checking for updates…' : 'Starting update…');
    try {
      const status = await send(command);
      ui.updateStatus = status;
      // A command reply is newer than the last pushed snapshot, even while online.
      if (ui.snap && ui.snap.state.runtime) ui.snap.state.runtime.update = status;
      renderUpdate();
      if (command === 'check_update' && !status.error) setText('update-settings-status', status.update_available ? 'An update is available.' : 'Check complete.');
    } catch (err) {
      setText('update-settings-status', messageOf(err));
      if (command === 'apply_update') showError(messageOf(err));
    } finally {
      ui.updateBusy = false;
      $('btn-update-now').disabled = false;
      $('btn-settings-update').disabled = false;
      const state = String(updateView() && updateView().state || '').toLowerCase();
      if (/download|ready|restart|install|apply/.test(state)) $('btn-update-now').disabled = $('btn-settings-update').disabled = true;
    }
  }

  function selectQuickTab(name, focus) {
    ui.qcTab = name;
    for (const item of ['deck', 'phone', 'tv']) {
      const tab = $('qc-tab-' + item);
      tab.setAttribute('aria-selected', String(item === name));
      tab.tabIndex = item === name ? 0 : -1;
    }
    $('qc-panel').setAttribute('aria-labelledby', 'qc-tab-' + name);
    if (ui.snap) renderQuickConnect(ui.snap);
    if (focus) $('qc-tab-' + name).focus();
  }

  // ---------- Tabs ----------

  const TAB_TITLE = {
    overview: 'Overview',
    devices: 'Devices & Sync',
    settings: 'Settings',
    diagnostics: 'Diagnostics',
  };

  function switchTab(name, focusHeading) {
    ui.tab = name;
    document.title = (TAB_TITLE[name] ? TAB_TITLE[name] + ' — ' : '') + 'StreamDeck';
    for (const button of document.querySelectorAll('.nav-item')) {
      if (button.dataset.tab === name) button.setAttribute('aria-current', 'page');
      else button.removeAttribute('aria-current');
    }
    for (const section of document.querySelectorAll('.tab')) section.hidden = section.id !== 'tab-' + name;
    $('main').scrollTop = 0;
    if (focusHeading) $('h-' + name).focus();
    if (name === 'diagnostics' && !ui.diagLoaded) {
      runChecks();
      loadLogs();
    }
  }

  // ---------- Wiring ----------

  function wire() {
    for (const button of document.querySelectorAll('.nav-item')) {
      button.addEventListener('click', () => switchTab(button.dataset.tab, true));
    }
    $('btn-check-update').addEventListener('click', () => updateAction('check_update'));
    for (const id of ['btn-update-now', 'btn-settings-update']) $(id).addEventListener('click', () => updateAction('apply_update'));
    $('btn-update-dismiss').addEventListener('click', () => { const status = updateView(); ui.updateDismissed = status && (status.latest_version || status.current_version || 'update'); renderUpdate(); });
    const qcOrder = ['deck', 'phone', 'tv'];
    for (const name of qcOrder) $('qc-tab-' + name).addEventListener('click', () => selectQuickTab(name, false));
    document.querySelector('.qc-tabs').addEventListener('keydown', (event) => {
      const at = qcOrder.indexOf(ui.qcTab);
      const next = event.key === 'ArrowRight' ? (at + 1) % 3 : event.key === 'ArrowLeft' ? (at + 2) % 3 : event.key === 'Home' ? 0 : event.key === 'End' ? 2 : -1;
      if (next >= 0) { event.preventDefault(); selectQuickTab(qcOrder[next], true); }
    });
    $('btn-error-dismiss').addEventListener('click', () => show('error-banner', false));

    $('btn-start').addEventListener('click', (e) => serviceAction('start', e.currentTarget));
    $('btn-stop').addEventListener('click', (e) => serviceAction('stop', e.currentTarget));
    $('btn-restart').addEventListener('click', (e) => serviceAction('restart', e.currentTarget));
    $('btn-restart-apply').addEventListener('click', (e) => serviceAction('restart', e.currentTarget));
    $('btn-restart-dismiss').addEventListener('click', () => show('restart-banner', false));
    for (const id of ['sw-autostart-ov', 'sw-autostart']) {
      $(id).addEventListener('change', (e) => setAutostart(e.currentTarget.checked, e.currentTarget));
    }
    $('btn-copy-url').addEventListener('click', (e) => {
      const url = ui.snap && activeWebUrl(ui.snap);
      if (url) copyText(url, e.currentTarget);
    });
    $('btn-copy-sync-url').addEventListener('click', (e) => {
      const url = ui.snap && activeWebUrl(ui.snap);
      if (url) copyText(url, e.currentTarget);
    });
    $('btn-copy-invite').addEventListener('click', (e) => {
      if (ui.snap) copyText(buildFriendInvite(ui.snap), e.currentTarget);
    });
    $('btn-copy-sync-invite').addEventListener('click', (e) => {
      if (ui.snap) copyText(buildFriendInvite(ui.snap), e.currentTarget);
    });
    $('btn-copy-diag-report').addEventListener('click', async (e) => {
      const btn = e.currentTarget;
      try {
        const res = await send('diag_report');
        if (res && res.report) await copyText(res.report, btn);
      } catch (err) {
        showError('Could not build diagnostics report: ' + rawMessage(err));
      }
    });

    // Devices and dialogs.
    $('btn-sync').addEventListener('click', (e) => {
      selectSyncTab(ui.syncTab, false);
      renderSync();
      openDialog($('dlg-sync'), e.currentTarget, $(ui.syncTab === 'deck' ? 'sync-tab-deck' : 'sync-tab-tv'));
    });
    $('btn-sync-done').addEventListener('click', () => $('dlg-sync').close());
    $('sync-tab-deck').addEventListener('click', () => selectSyncTab('deck', true));
    $('sync-tab-tv').addEventListener('click', () => selectSyncTab('tv', true));
    document.querySelector('#dlg-sync [role="tablist"]').addEventListener('keydown', (e) => {
      const order = ['deck', 'tv'];
      const at = order.indexOf(ui.syncTab);
      let next = null;
      if (e.key === 'ArrowRight') next = order[(at + 1) % order.length];
      else if (e.key === 'ArrowLeft') next = order[(at + order.length - 1) % order.length];
      else if (e.key === 'Home') next = order[0];
      else if (e.key === 'End') next = order[order.length - 1];
      if (next) {
        e.preventDefault();
        selectSyncTab(next, true);
      }
    });
    $('rename-form').addEventListener('submit', submitRename);
    $('btn-rename-cancel').addEventListener('click', () => $('dlg-rename').close());
    $('rename-input').addEventListener('input', () => {
      if (!$('rename-err').hidden && ui.renameTarget) setFieldError($('rename-input'), 'rename-err', nameProblem($('rename-input').value, ui.renameTarget.kind));
    });
    $('btn-confirm-cancel').addEventListener('click', () => $('dlg-confirm').close());
    $('btn-confirm-ok').addEventListener('click', confirmRemove);
    for (const id of ['dlg-sync', 'dlg-rename', 'dlg-confirm']) $(id).addEventListener('close', restoreFocus);

    // Settings.
    const form = $('settings-form');
    form.addEventListener('input', onSettingsInput);
    form.addEventListener('change', onSettingsInput);
    form.addEventListener('submit', saveSettings);
    $('btn-discard').addEventListener('click', discardSettings);
    for (const button of document.querySelectorAll('[data-preset]')) button.addEventListener('click', () => {
      if (!ui.snap) return;
      const values = { lan: [120, 2.5], wifi: [65, 2.5], remote: [25, 1.5] }[button.dataset.preset];
      for (const [id, value] of [['set-codec', 'hevc10'], ['set-max-bitrate', values[0]], ['set-min-bitrate', values[1]]]) {
        const el = $(id); el.value = String(value); onSettingsInput({ target: el });
      }
      validateSettings();
    });

    // Diagnostics.
    $('btn-run-checks').addEventListener('click', runChecks);
    $('btn-log-refresh').addEventListener('click', loadLogs);
    $('log-filter').addEventListener('input', renderLogs);
    $('log-lines').addEventListener('change', loadLogs);
    $('btn-log-copy').addEventListener('click', (e) => copyText($('log-view').textContent, e.currentTarget));
    window.setInterval(() => {
      if (ui.tab === 'diagnostics' && $('log-follow').checked && !document.hidden) loadLogs();
    }, LOG_FOLLOW_MS);

    window.setInterval(tickCountdowns, 1000);
  }

  wire();
  refresh();
})();
