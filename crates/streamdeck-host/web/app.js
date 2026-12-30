// StreamDeck browser client. Receives the PC's picture and sound over WebRTC and sends controllers, keyboard and
// mouse back over two data channels (see src/web/protocol.rs). Written for TV browsers too: plain ES2017, and every
// screen works with nothing but a remote's arrows, OK and Back (see "TV remote" below).
//
// Which keys reach the PC (the rule, also in the README):
// * Only while a stream plays with "Controls on this screen" on, no screen or menu showing, and "Keyboard and mouse"
//   on. That setting starts off on TV browsers and on everywhere else; the first TV-only key (a remote's Back, its
//   colour keys) turns it off while nobody has chosen it yet. With it off, the remote's keys and the mouse (a magic
//   remote's pointer) only work the page: OK or a click opens the menu, Back opens it, arrows show how.
// * Never: a TV remote's own Back keys (BrowserBack, GoBack, webOS 461, Tizen 10009) and Ctrl + Shift + M; they open
//   the menu. Escape goes to the game only while keys reach the PC (a real keyboard's Esc), otherwise it is Back;
//   held for a second it opens the menu even then (some remotes' Back is Esc).
// * While the menu is open, nothing reaches the PC: keys move through the menu and controllers send a resting pad.
'use strict';

(function () {
  const $ = (id) => document.getElementById(id);
  const video = $('video');

  // ---------------------------------------------------------------------------------------------- storage & API
  const store = {
    get(key, fallback) {
      try {
        const v = localStorage.getItem('streamdeck.' + key);
        return v === null ? fallback : JSON.parse(v);
      } catch (e) {
        return fallback;
      }
    },
    set(key, value) {
      try {
        localStorage.setItem('streamdeck.' + key, JSON.stringify(value));
      } catch (e) { /* private mode: settings last for this visit only */ }
    },
  };

  async function api(path, body, extra) {
    const headers = {};
    const token = store.get('token', null);
    if (token) headers.Authorization = 'Bearer ' + token;
    const init = Object.assign({ method: body === undefined ? 'GET' : 'POST', headers: headers, cache: 'no-store' }, extra);
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
    let res;
    try {
      res = await fetch(path, init);
    } catch (e) {
      const err = new Error('The PC does not answer. Is it on, with StreamDeck running?');
      err.network = true;
      throw err;
    }
    let data = {};
    try { data = await res.json(); } catch (e) { /* empty body */ }
    if (!res.ok) {
      // The PC's error texts are written for people (see web/mod.rs); a missing one gets a plain sentence.
      const said = typeof data.error === 'string' && data.error ? data.error : 'The PC could not do that (error ' + res.status + ').';
      const err = new Error(/[.!?]$/.test(said) ? said : said + '.');
      err.status = res.status;
      throw err;
    }
    return data;
  }

  // Plain words for what went wrong, never an exception's own text: the PC's answers are written for people, the
  // network failing has its own sentence (see api()), and anything else is the browser's doing.
  function friendly(e) {
    if (e && (e.status || e.network)) return e.message;
    if (typeof DOMException !== 'undefined' && e instanceof DOMException) return 'This browser could not play the PC\'s stream.';
    return 'Something went wrong on this screen. Try again.';
  }

  // ------------------------------------------------------------------------------------------------------ screens
  const screens = ['loading', 'pair', 'home'];
  function show(name) {
    screens.forEach((s) => { $(s).hidden = s !== name; });
    focusEl(defaultFocus($(name)));
  }

  let toastTimer = 0;
  let countdownTimer = 0;
  let isWaiting = false;

  function toast(text, ms) {
    clearInterval(countdownTimer);
    clearTimeout(toastTimer);
    const el = $('toast');
    if (isWaiting) {
      el.hidden = true;
      $('waitText').textContent = text || 'Connecting…';
      $('waitHost').textContent = hostName();
      $('waitSub').hidden = true;
      $('waitSub').textContent = '';
      return;
    }
    el.textContent = text || '';
    el.hidden = !text;
    if (text && ms) toastTimer = setTimeout(() => { el.hidden = true; }, ms);
  }

  // "<what happened>" with a separate live countdown line while waiting to retry.
  function countdown(text, at) {
    clearInterval(countdownTimer);
    clearTimeout(toastTimer);
    $('toast').hidden = true;
    $('waitText').textContent = text;
    $('waitHost').textContent = hostName();
    const sub = $('waitSub');
    sub.hidden = false;
    const render = () => {
      const left = Math.max(1, Math.ceil((at - performance.now()) / 1000));
      sub.textContent = 'Trying again in ' + left + ' s…';
    };
    render();
    countdownTimer = setInterval(render, 500);
  }

  // A hint for the remote; never over a waiting status card.
  let hintAt = 0;
  function hint(text) {
    if (isWaiting) return;
    const now = performance.now();
    if (now - hintAt < 1500 && $('toast').textContent === text) return;
    hintAt = now;
    toast(text, 3500);
  }

  function setWaiting(on) {
    isWaiting = !!on;
    document.body.classList.toggle('waiting', isWaiting);
    $('waitOverlay').hidden = !isWaiting;
    if (!isWaiting) {
      clearInterval(countdownTimer);
      $('waitSub').hidden = true;
      $('waitSub').textContent = '';
    } else {
      $('toast').hidden = true;
      $('waitHost').textContent = hostName();
    }
  }

  function setStatus(id, text, isError) {
    const el = $(id);
    el.textContent = text || '';
    el.classList.toggle('error', !!isError);
  }

  function setGamepadNote(text, kind) {
    const row = $('gamepadRow');
    const note = $('gamepadNote');
    note.textContent = text || '';
    note.classList.toggle('pad-ready', kind === 'ready');
    note.classList.toggle('warn', kind === 'warn');
    row.hidden = !text;
  }

  let status = { host: 'the PC', input: true, audio: true, av1: false };
  let bootTimer = 0;
  function hostName() {
    return status.host && status.host !== 'the PC' ? status.host : location.hostname;
  }

  async function boot() {
    clearTimeout(bootTimer);
    if (!window.isSecureContext) {
      setGamepadNote('HTTP mode: browsers hide controllers until opened on HTTPS.', 'warn');
    }
    if (!window.RTCPeerConnection) {
      setStatus('loadingText', 'This browser cannot play StreamDeck streams (it has no WebRTC). Try another browser '
        + 'on the TV, or another device.', true);
      $('retryNow').hidden = true;
      return;
    }
    try {
      status = await api('/api/status');
    } catch (e) {
      const why = e.network ? 'The PC at ' + location.hostname + ' does not answer. Is it on, with StreamDeck running?'
        : friendly(e);
      setStatus('loadingText', why + ' Trying again every few seconds.', true);
      $('retryNow').hidden = false;
      if (!$('loading').hidden) ensureFocus($('loading'));
      bootTimer = setTimeout(boot, 3000);
      return;
    }
    document.querySelectorAll('.host').forEach((el) => { el.textContent = status.host; });
    $('av1Badge').hidden = !status.av1;
    $('updateBadge').hidden = !status.update_available;
    $('updateBadge').textContent = status.update_available ? 'Host update available' + (status.latest_version ? ': ' + status.latest_version : '') : '';
    renderAllSettings();
    renderHomeSummary();
    show(status.paired ? 'home' : 'pair');
  }
  $('retryNow').addEventListener('click', () => {
    setStatus('loadingText', 'Looking for the PC…');
    boot();
  });

  // ------------------------------------------------------------------------------------------------------ pairing
  // Typed with the remote's number keys (or a keyboard's), or with the keypad on the page; six digits pair at once.
  let code = '';
  let codeAsked = false;
  let pairing = false;

  function renderCode() {
    $('pairCodeInput').disabled = !codeAsked || pairing;
    $('pairCodeInput').value = code;
    const boxes = $('codeBoxes').children;
    for (let i = 0; i < boxes.length; i++) {
      const ch = code[i] || '';
      boxes[i].textContent = ch;
      boxes[i].classList.toggle('filled', !!ch);
      boxes[i].classList.toggle('next', codeAsked && i === code.length);
    }
    $('codeBoxes').setAttribute('aria-label', 'Code: ' + (code ? code.split('').join(' ') : 'empty'));
    document.querySelectorAll('[data-digit]').forEach((el) => { el.disabled = !codeAsked || pairing; });
    $('erase').disabled = !codeAsked || pairing || !code.length;
    $('pairButton').disabled = !codeAsked || pairing || code.length !== 6;
  }

  function typeDigit(d) {
    if (!codeAsked || pairing || code.length >= 6) return;
    code += d;
    renderCode();
    setStatus('pairStatus', '');
    if (code.length === 6) pair();
  }

  function eraseDigit() {
    if (!codeAsked || pairing) return;
    code = code.slice(0, -1);
    renderCode();
  }

  $('askCode').addEventListener('click', async () => {
    setStatus('pairStatus', 'Asking the PC for a code…');
    try {
      await api('/api/pair/request', {});
      codeAsked = true;
      renderCode();
      setStatus('pairStatus', 'Step 2: Enter the six-digit code shown on the PC.');
      if (!$('pair').hidden) focusEl($('pad1'));
    } catch (e) {
      setStatus('pairStatus', friendly(e), true);
    }
  });

  function autoDeviceName() {
    const ua = navigator.userAgent;
    const known = [['Web0S', 'LG TV'], ['Tizen', 'Samsung TV'], ['SMART-TV', 'Smart TV'], ['Android TV', 'Android TV'],
      ['BRAVIA', 'Sony TV'], ['CrKey', 'Chromecast'], ['AFT', 'Fire TV'], ['Android', 'Android'], ['iPhone', 'iPhone'],
      ['iPad', 'iPad'], ['Macintosh', 'Mac'], ['Windows', 'Windows'], ['Linux', 'Linux']];
    for (let i = 0; i < known.length; i++) if (ua.indexOf(known[i][0]) >= 0) return known[i][1] + ' browser';
    return 'browser';
  }

  function deviceNameOptions() {
    const auto = autoDeviceName();
    const presets = ['Living Room TV', 'Bedroom TV', 'Den TV', 'Tablet', 'Laptop'];
    const opts = [[auto, auto]];
    for (let i = 0; i < presets.length; i++) {
      if (presets[i] !== auto) opts.push([presets[i], presets[i]]);
    }
    return opts;
  }

  async function pair() {
    if (pairing) return;
    if (code.length !== 6) {
      setStatus('pairStatus', 'The code has six digits.', true);
      return;
    }
    pairing = true;
    setStatus('pairStatus', 'Checking the code…');
    try {
      const res = await api('/api/pair', { code: code, name: SETTINGS.deviceName.value });
      store.set('token', res.token);
      setStatus('pairStatus', '');
      setStatus('homeStatus', 'Paired. Press OK to play.');
      show('home');
    } catch (e) {
      setStatus('pairStatus', friendly(e), true);
    } finally {
      pairing = false;
      code = '';
      renderCode();
    }
  }
  document.querySelectorAll('[data-digit]').forEach((el) => {
    el.addEventListener('click', () => typeDigit(el.getAttribute('data-digit')));
  });
  $('pairCodeInput').addEventListener('input', (e) => { code = e.target.value.replace(/\D/g, '').slice(0, 6); renderCode(); if (code.length === 6) pair(); });
  $('erase').addEventListener('click', eraseDigit);
  $('pairButton').addEventListener('click', pair);
  document.addEventListener('paste', (e) => {
    if ($('pair').hidden || !e.clipboardData || e.target === $('pairCodeInput')) return;
    const digits = e.clipboardData.getData('text').replace(/\D/g, '').slice(0, 6 - code.length);
    e.preventDefault();
    for (let i = 0; i < digits.length; i++) typeDigit(digits[i]);
  });
  renderCode();

  // ----------------------------------------------------------------------------------------------------- settings
  // Session state referenced by renderLiveBitrate() during initial render.
  let pc = null;
  let sessionId = null;
  let streaming = false; // the user wants a stream (reconnects keep it so)
  let channels = { input: null, pad: null };
  let current = null; // settings of the running stream
  let hostRate = { applied: 0, max: 0 };
  let hostTelemetry = { rtt: 0, loss: 0, pressure: 0 };
  let reconnectTimer = 0;
  let disconnectTimer = 0;
  let wakeLock = null;

  // Each setting is a row (a button) with its value: left and right change it, OK steps forward. The same setting may
  // appear twice (on the start screen and in the menu's Quality page); every copy shows the one value.
  const TV_UA = /Web0S|webOS|Tizen|SMART-TV|SmartTV|Android TV|BRAVIA|CrKey|AFT[A-Z]|HbbTV|NetCast|VIDAA|Roku/i;
  const DEVICE_NAME_OPTIONS = deviceNameOptions();
  const PRESETS = {
    mobile: { resolution: '1280x720', fps: '60', kbps: '8000' },
    pc120: { resolution: '1920x1080', fps: '120', kbps: '50000' },
    qhd: { resolution: '2560x1440', fps: '60', kbps: '50000' },
    wifi: { resolution: '1920x1080', fps: '60', kbps: '15000' },
    balanced: { resolution: '1920x1080', fps: '60', kbps: '25000' },
    crisp: { resolution: '1920x1080', fps: '60', kbps: '35000' },
    ultra: { resolution: '1920x1080', fps: '60', kbps: '50000' },
    cinema4k: { resolution: '3840x2160', fps: '60', kbps: '65000' },
  };
  const NAMED_PRESETS = ['mobile', 'wifi', 'balanced', 'crisp', 'pc120', 'qhd', 'cinema4k'];

  const SETTINGS = {
    deviceMode: { value: 'auto', options: [['auto', 'Auto'], ['desktop', 'Desktop'], ['mobile', 'Mobile'], ['tv', 'TV']] },
    touchMode: { value: 'off', options: [['off', 'Off'], ['touchpad', 'Touchpad'], ['gamepad', 'Gamepad']] },
    touchOpacity: { value: 'medium', options: [['low', 'Low'], ['medium', 'Medium'], ['high', 'High']] },
    volume: { value: '100', options: Array.from({length: 11}, (_, i) => [String(i * 10), String(i * 10) + '%']) },
    deviceName: { value: DEVICE_NAME_OPTIONS[0][0], options: DEVICE_NAME_OPTIONS },
    preset: { value: 'crisp',
      options: [['mobile', 'Mobile'], ['pc120', 'PC 120'], ['qhd', 'QHD'], ['wifi', 'Wi-Fi Safe'], ['balanced', 'Balanced'], ['crisp', 'Crisp TV'], ['ultra', 'Ultra'],
        ['cinema4k', '4K Cinema'], ['custom', 'Custom']] },
    resolution: { value: '1920x1080',
      options: [['1280x720', '720p'], ['1920x1080', '1080p'], ['2560x1440', '1440p'], ['3840x2160', '4K']] },
    fps: { value: '60', options: [['30', '30'], ['60', '60'], ['90', '90'], ['120', '120']] },
    kbps: { value: '35000',
      options: [['1000', '1 Mbps'], ['2000', '2 Mbps'], ['4000', '4 Mbps'], ['6000', '6 Mbps'], ['8000', '8 Mbps'], ['10000', '10 Mbps'], ['15000', '15 Mbps'], ['20000', '20 Mbps'], ['25000', '25 Mbps'],
        ['35000', '35 Mbps'], ['50000', '50 Mbps'], ['65000', '65 Mbps'], ['80000', '80 Mbps']] },
    fit: { value: 'fit',
      options: [['fit', 'Fit'], ['fill', 'Fill screen'], ['safe', 'TV safe (95%)'], ['stretch', 'Stretch']] },
    audio: { toggle: true, value: true },
    input: { toggle: true, value: true },
    keyboard: { toggle: true, value: !TV_UA.test(navigator.userAgent) },
  };

  Object.keys(SETTINGS).forEach((name) => {
    if (name === 'preset') return;
    const s = SETTINGS[name];
    const saved = store.get('setting.' + name, null);
    if (saved === null) return;
    if (s.toggle) s.value = !!saved;
    else if (optionIndex(s, String(saved)) >= 0) s.value = String(saved);
  });

  function detectedDevice() {
    if (TV_UA.test(navigator.userAgent)) return 'tv';
    const coarse = window.matchMedia && (window.matchMedia('(pointer: coarse)').matches || window.matchMedia('(hover: none)').matches);
    return coarse && Math.min(window.innerWidth, window.innerHeight) <= 1024 ? 'mobile' : 'desktop';
  }
  function applyDevice() {
    const device = SETTINGS.deviceMode.value === 'auto' ? detectedDevice() : SETTINGS.deviceMode.value;
    if (document.documentElement.getAttribute('data-device') !== device && streaming) resetVirtual();
    document.documentElement.setAttribute('data-device', device);
    if (store.get('setting.touchMode', null) === null) {
      SETTINGS.touchMode.value = device === 'mobile' ? 'touchpad' : 'off';
      renderSetting('touchMode');
    }
    updateTouchUI();
  }
  window.addEventListener('resize', applyDevice);
  function detectPreset(resolution, fps, kbps) {
    for (let i = 0; i < NAMED_PRESETS.length; i++) {
      const key = NAMED_PRESETS[i];
      const p = PRESETS[key];
      if (p.resolution === resolution && p.fps === fps && p.kbps === kbps) return key;
    }
    return 'custom';
  }
  SETTINGS.preset.value = detectPreset(SETTINGS.resolution.value, SETTINGS.fps.value, SETTINGS.kbps.value);

  function optionIndex(s, value) {
    for (let i = 0; i < s.options.length; i++) if (s.options[i][0] === value) return i;
    return -1;
  }
  function optionLabel(name) {
    const s = SETTINGS[name];
    const i = optionIndex(s, s.value);
    return i >= 0 ? s.options[i][1] : s.value;
  }

  function applyVideoFit() {
    const fit = SETTINGS.fit.value;
    document.body.classList.toggle('fit-fill', fit === 'fill');
    document.body.classList.toggle('fit-safe', fit === 'safe');
    document.body.classList.toggle('fit-stretch', fit === 'stretch');
  }

  function renderHomeSummary() {
    const box = $('homeSummary');
    if (!box) return;
    while (box.firstChild) box.removeChild(box.firstChild);
    const items = [
      optionLabel('resolution') + ' · ' + SETTINGS.fps.value + ' fps',
      optionLabel('kbps'),
      optionLabel('fit'),
      settingOn('audio') ? 'Sound on' : 'Muted',
    ];
    for (let i = 0; i < items.length; i++) {
      const chip = document.createElement('span');
      chip.className = 'badge';
      chip.textContent = items[i];
      box.appendChild(chip);
    }
  }

  // Why a setting cannot be changed here, or '' when it can.
  function settingLocked(name) {
    if (name === 'audio' && status.audio === false) return 'Off on the PC';
    if (name === 'input' && status.input === false) return 'Off on the PC';
    if (name === 'keyboard' && (status.input === false || !SETTINGS.input.value)) return 'Off';
    return '';
  }
  function settingOn(name) {
    return SETTINGS[name].value && !settingLocked(name);
  }

  function renderSetting(name) {
    const s = SETTINGS[name];
    const locked = settingLocked(name);
    document.querySelectorAll('[data-setting="' + name + '"]').forEach((el) => {
      el.disabled = !!locked;
      let text;
      if (s.toggle) {
        text = locked || (s.value ? 'On' : 'Off');
        el.setAttribute('aria-pressed', String(!locked && s.value));
      } else if (name === 'preset') {
        const i = NAMED_PRESETS.indexOf(s.value);
        text = optionLabel(name);
        const arrows = el.querySelectorAll('[data-step]');
        if (arrows.length === 2) {
          arrows[0].classList.toggle('end', i === 0);
          arrows[1].classList.toggle('end', i === NAMED_PRESETS.length - 1);
        }
      } else {
        const i = optionIndex(s, s.value);
        text = optionLabel(name);
        const arrows = el.querySelectorAll('[data-step]');
        if (arrows.length === 2) {
          arrows[0].classList.toggle('end', i <= 0);
          arrows[1].classList.toggle('end', i >= s.options.length - 1);
        }
      }
      el.querySelector('.text').textContent = text;
    });
  }
  function renderAllSettings() {
    Object.keys(SETTINGS).forEach(renderSetting);
    applyVideoFit();
    renderHomeSummary();
    renderLiveBitrate();
  }

  function syncPreset(save) {
    const next = detectPreset(SETTINGS.resolution.value, SETTINGS.fps.value, SETTINGS.kbps.value);
    if (SETTINGS.preset.value !== next) {
      SETTINGS.preset.value = next;
      if (save !== false) store.set('setting.preset', next);
      renderSetting('preset');
    }
  }

  function setSetting(name, value, save) {
    const s = SETTINGS[name];
    if (name === 'preset') {
      if (!PRESETS[value]) {
        if (s.value === value) return;
        s.value = value;
        renderSetting('preset');
        return;
      }
      const p = PRESETS[value];
      s.value = value;
      if (save !== false) store.set('setting.preset', value);
      SETTINGS.resolution.value = p.resolution;
      SETTINGS.fps.value = p.fps;
      SETTINGS.kbps.value = p.kbps;
      if (save !== false) {
        store.set('setting.resolution', p.resolution);
        store.set('setting.fps', p.fps);
        store.set('setting.kbps', p.kbps);
      }
      renderSetting('preset');
      renderSetting('resolution');
      renderSetting('fps');
      renderSetting('kbps');
      renderHomeSummary();
      renderLiveBitrate();
      return;
    }
    if (s.value === value) return;
    s.value = value;
    if (save !== false) store.set('setting.' + name, value);
    renderSetting(name);
    if (name === 'resolution' || name === 'fps' || name === 'kbps') syncPreset(save);
    if (name === 'fit') applyVideoFit();
    if (name === 'deviceMode') applyDevice();
    if (name === 'touchMode' || name === 'touchOpacity') { resetVirtual(); updateTouchUI(); }
    if (name === 'volume') video.volume = Number(value) / 100;
    if (name === 'input') renderSetting('keyboard');
    if (name === 'keyboard') keyboardChanged();
    if (name === 'kbps') renderLiveBitrate();
    renderHomeSummary();
  }

  // Steps a setting: toggles flip; lists move by `delta`, wrapping only when `wrap` (OK), stopping at the ends for
  // left and right so the ends are noticed.
  function stepSetting(name, delta, wrap) {
    const s = SETTINGS[name];
    if (settingLocked(name)) return;
    if (s.toggle) {
      setSetting(name, !s.value);
      return;
    }
    if (name === 'preset') {
      const idx = NAMED_PRESETS.indexOf(s.value);
      let nextIdx;
      if (idx < 0) nextIdx = delta >= 0 ? 0 : NAMED_PRESETS.length - 1;
      else if (wrap) nextIdx = (idx + delta + NAMED_PRESETS.length) % NAMED_PRESETS.length;
      else nextIdx = Math.max(0, Math.min(NAMED_PRESETS.length - 1, idx + delta));
      setSetting('preset', NAMED_PRESETS[nextIdx]);
      return;
    }
    const n = s.options.length;
    const i = optionIndex(s, s.value);
    const next = wrap ? (i + delta + n) % n : Math.max(0, Math.min(n - 1, i + delta));
    setSetting(name, s.options[next][0]);
  }

  document.querySelectorAll('[data-setting]').forEach((el) => {
    el.addEventListener('click', (e) => {
      const arrow = e.target && e.target.closest ? e.target.closest('[data-step]') : null;
      stepSetting(el.getAttribute('data-setting'), arrow ? Number(arrow.getAttribute('data-step')) : 1, !arrow);
    });
  });
  renderAllSettings();

  // A key only a TV remote has: the remote is what is in hand, so its keys should not reach the PC, unless someone
  // already chose otherwise.
  function noticeRemote() {
    if (store.get('setting.keyboard', null) !== null || !SETTINGS.keyboard.value) return;
    setSetting('keyboard', false);
  }

  function wantedSettings() {
    const size = SETTINGS.resolution.value.split('x').map(Number);
    return {
      width: size[0], height: size[1], fps: Number(SETTINGS.fps.value), kbps: Number(SETTINGS.kbps.value),
      audio: settingOn('audio'), input: settingOn('input'),
    };
  }

  // ------------------------------------------------------------------------------------------------------ session
  // What this browser decodes: every H.264 profile-level-id it lists (the PC encodes the best of them; most list
  // High or Main besides the Constrained Baseline every browser has), and its codec names for the PC's log.
  function receiverCodecs() {
    const out = { h264: [], codecs: [] };
    if (!window.RTCRtpReceiver || !RTCRtpReceiver.getCapabilities) return out;
    ['video', 'audio'].forEach((kind) => {
      const caps = RTCRtpReceiver.getCapabilities(kind);
      (caps ? caps.codecs : []).forEach((c) => {
        const m = /profile-level-id=([0-9a-f]{6})/i.exec(c.sdpFmtpLine || '');
        if (/^video\/h264$/i.test(c.mimeType) && m && out.h264.indexOf(m[1].toLowerCase()) < 0) out.h264.push(m[1].toLowerCase());
        if (/^[a-z0-9\/._-]{1,32}$/i.test(c.mimeType) && out.codecs.indexOf(c.mimeType) < 0) out.codecs.push(c.mimeType);
      });
    });
    out.h264 = out.h264.slice(0, 32);
    out.codecs = out.codecs.slice(0, 32);
    return out;
  }

  // Whether this browser decodes AV1 smoothly in hardware at the stream's size, rate and bitrate. AV1 needs about a
  // third fewer bits than H.264 for the same picture, but decoded in software it would overwhelm a TV's processor,
  // so the PC sends AV1 only when the answer is power-efficient (hardware).
  async function av1InHardware(s) {
    if (!navigator.mediaCapabilities || !navigator.mediaCapabilities.decodingInfo) return false;
    const videoInfo = { contentType: 'video/AV1', width: s.width, height: s.height, bitrate: s.kbps * 1000, framerate: s.fps };
    try {
      const info = await navigator.mediaCapabilities.decodingInfo({ type: 'webrtc', video: videoInfo });
      return !!(info.supported && info.smooth && info.powerEfficient);
    } catch (e) {
      return false; // older browsers know no 'webrtc' type
    }
  }

  // Browsers play Opus in mono unless the answer says stereo.
  function stereo(sdp) {
    return sdp.replace(/a=fmtp:(\d+) ([^\r\n]*)/g, (line, pt, params) => {
      if (!new RegExp('a=rtpmap:' + pt + ' opus/', 'i').test(sdp) || /stereo=1/.test(params)) return line;
      return 'a=fmtp:' + pt + ' ' + params + ';stereo=1;sprop-stereo=1';
    });
  }

  function waitForGathering(conn, ms) {
    if (conn.iceGatheringState === 'complete') return Promise.resolve();
    return new Promise((resolve) => {
      const done = () => { conn.removeEventListener('icegatheringstatechange', check); resolve(); };
      const check = () => { if (conn.iceGatheringState === 'complete') done(); };
      conn.addEventListener('icegatheringstatechange', check);
      setTimeout(done, ms);
    });
  }

  function closePeer() {
    if (pc) {
      pc.onconnectionstatechange = null;
      try { pc.close(); } catch (e) { /* closed already */ }
    }
    pc = null;
    channels = { input: null, pad: null };
    hostRate = { applied: 0, max: 0 };
    lastStats = null;
    lastSound = null;
    video.srcObject = null;
  }

  async function startStream() {
    clearTimeout(reconnectTimer);
    streaming = true;
    current = wantedSettings();
    hostRate = { applied: current.kbps, max: current.kbps };
    setStatus('homeStatus', '');
    hideScreensForStream();
    armBackTrap();
    setWaiting(true);
    toast('Connecting to ' + hostName() + '…');
    try {
      if (document.documentElement.requestFullscreen && !document.fullscreenElement) {
        try { const request = document.documentElement.requestFullscreen(); if (request && request.catch) request.catch(() => {}); } catch (_) {}
      }
      if (navigator.wakeLock && !wakeLock) {
        navigator.wakeLock.request('screen').then((l) => { wakeLock = l; l.addEventListener('release', () => { wakeLock = null; }); })
          .catch(() => {});
      }
      await connect();
    } catch (e) {
      if (e.status === 401) {
        store.set('token', null);
        stopStream();
        show('pair');
        setStatus('pairStatus', 'The PC no longer knows this screen. Pair it again.', true);
        return;
      }
      if (isPermanent(e)) {
        // Trying again would fail the same way and start (and stop) a capture on the PC each time.
        stopStream();
        setStatus('homeStatus', 'The stream could not start. ' + friendly(e), true);
        return;
      }
      retry(e.network ? 'Can\'t reach the PC.' : friendly(e));
    }
  }

  // Errors that do not go away by waiting: the browser refused the PC's offer, or the PC refused the request.
  function isPermanent(e) {
    if (typeof DOMException !== 'undefined' && e instanceof DOMException) return true;
    return e.status === 400 || e.status === 403 || e.status === 404;
  }

  let iceFailures = 0;

  async function connect() {
    closePeer();
    const conn = new RTCPeerConnection({ bundlePolicy: 'max-bundle' });
    pc = conn;
    const stream = new MediaStream();
    conn.ontrack = (e) => {
      stream.addTrack(e.track);
      // As little waiting as the browser allows: the picture shows as soon as it is decoded.
      try { e.receiver.jitterBufferTarget = 0; } catch (err) { /* older browser */ }
      try { e.receiver.playoutDelayHint = 0; } catch (err) { /* not Chrome */ }
      if (video.srcObject !== stream) video.srcObject = stream;
      video.muted = !current.audio || !soundOn;
      video.play().catch(() => {
        // Sound may need a gesture first; the picture never does.
        video.muted = true;
        video.play().catch(() => {});
        if (current.audio && soundOn) toast('Sound muted by browser — press OK to unmute.', 6000);
      });
    };
    conn.ondatachannel = (e) => {
      const ch = e.channel;
      ch.binaryType = 'arraybuffer';
      if (ch.label === 'input') {
        channels.input = ch;
        ch.onmessage = (m) => onHostMessage(m.data);
        // The PC ended the stream (it was replaced, or the PC is shutting down).
        ch.onclose = () => { if (pc === conn) retry('The stream ended on the PC.'); };
      } else if (ch.label === 'pad') {
        channels.pad = ch;
      }
    };
    conn.onconnectionstatechange = () => {
      if (pc !== conn) return;
      if (conn.connectionState === 'connected') {
        retryMs = FIRST_RETRY_MS;
        iceFailures = 0;
        setWaiting(false);
        if (soundBlocked()) toast('Sound muted by browser — press OK to unmute.', 6000);
        else toast('', 0);
        showMenuButton();
        renderMenuStreamMeta();
        clearTimeout(disconnectTimer);
      } else if (conn.connectionState === 'failed' || conn.connectionState === 'closed') {
        iceFailures += 1;
        if (iceFailures >= 2) {
          retry('Media connection blocked. Allow UDP ports 47991–47995 on the host PC firewall.');
        } else {
          retry('The connection to the PC broke.');
        }
      } else if (conn.connectionState === 'disconnected') {
        clearTimeout(disconnectTimer);
        disconnectTimer = setTimeout(() => {
          if (pc === conn && conn.connectionState === 'disconnected') retry('The PC stopped answering.');
        }, 4000);
      }
    };

    const codecs = receiverCodecs();
    const av1 = codecs.codecs.some((c) => /^video\/av1$/i.test(c)) && await av1InHardware(current);
    if (pc !== conn) return;
    const offer = await api('/api/session', {
      width: current.width, height: current.height, fps: current.fps, kbps: current.kbps,
      h264_profiles: codecs.h264, codecs: codecs.codecs, av1: av1, audio: current.audio, input: current.input,
    });
    if (pc !== conn) return;
    sessionId = offer.id;
    videoName = offer.video || 'H.264';
    if (offer.width && offer.height) {
      current.width = offer.width;
      current.height = offer.height;
    }
    if (offer.fps) current.fps = offer.fps;
    if (offer.kbps) {
      current.kbps = offer.kbps;
      hostRate = { applied: offer.kbps, max: offer.kbps };
    }
    renderMenuStreamMeta();
    await conn.setRemoteDescription({ type: 'offer', sdp: offer.sdp });
    const answer = await conn.createAnswer();
    await conn.setLocalDescription({ type: 'answer', sdp: stereo(answer.sdp) });
    // The PC finds this browser from its connection checks as well, so a short wait is enough.
    await waitForGathering(conn, 1500);
    if (pc !== conn) return;
    await api('/api/session/answer', { id: sessionId, sdp: conn.localDescription.sdp });
  }

  // Waits 2 s, then twice as long after each failure up to 30 s, with some jitter; a connection that works resets it.
  const FIRST_RETRY_MS = 2000;
  let retryMs = FIRST_RETRY_MS;
  function retry(message) {
    if (!streaming) return;
    closePeer();
    const wait = Math.round(retryMs * (0.75 + Math.random() * 0.5));
    retryMs = Math.min(retryMs * 2, 30000);
    setWaiting(true);
    countdown(message, performance.now() + wait);
    clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(() => { if (streaming) startStream(); }, wait);
  }

  function stopStream() {
    streaming = false;
    clearTimeout(reconnectTimer);
    const id = sessionId;
    sessionId = null;
    closePeer();
    if (id !== null) api('/api/session/stop', { id: id }, { keepalive: true }).catch(() => {});
    if (wakeLock) { wakeLock.release().catch(() => {}); wakeLock = null; }
    if (document.exitPointerLock && document.pointerLockElement) document.exitPointerLock();
    if (document.fullscreenElement && document.exitFullscreen) {
      try { const result = document.exitFullscreen(); if (result && result.catch) result.catch(() => {}); } catch (_) {}
    }
    $('menu').hidden = true;
    $('menuButton').hidden = true;
    $('stats').hidden = true;
    resetVirtual(); updateTouchUI();
    setWaiting(false);
    toast('', 0);
    show('home');
  }

  // Settings changed in the menu: a new stream with them. The PC replaces the old stream when the new one starts.
  function restartStream() {
    closeMenu();
    clearTimeout(reconnectTimer);
    retryMs = FIRST_RETRY_MS;
    closePeer();
    startStream();
  }

  function hideScreensForStream() {
    screens.forEach((s) => { $(s).hidden = true; });
    updateStatsMode();
    updateTouchUI();
    if ($('menu').hidden) video.focus();
  }

  $('start').addEventListener('click', startStream);
  window.addEventListener('pagehide', () => {
    if (sessionId !== null) api('/api/session/stop', { id: sessionId }, { keepalive: true }).catch(() => {});
  });

  // ---------------------------------------------------------------------------------------------- host messages
  function onHostMessage(data) {
    if (!(data instanceof ArrayBuffer) || data.byteLength < 1) return;
    const v = new DataView(data);
    const kind = v.getUint8(0);
    if (kind === 1 && data.byteLength >= 7) {
      rumble(v.getUint16(1, true), v.getUint16(3, true), v.getUint16(5, true));
    } else if (kind === 2 && data.byteLength >= 9) {
      hostRate = { applied: v.getUint32(1, true), max: v.getUint32(5, true) };
      renderLiveBitrate();
      renderMenuStreamMeta();
    } else if (kind === 3 && data.byteLength >= 6) {
      hostTelemetry = { rtt: v.getUint16(1, true) / 10, loss: v.getUint16(3, true), pressure: v.getUint8(5) };
    }
  }

  function rumble(low, high, ms) {
    const pad = activePad();
    const actuator = pad && pad.vibrationActuator;
    if (!actuator) return;
    if (low === 0 && high === 0) {
      if (actuator.reset) actuator.reset().catch(() => {});
      return;
    }
    if (actuator.playEffect) {
      actuator.playEffect('dual-rumble', {
        startDelay: 0, duration: Math.min(ms || 1000, 5000), strongMagnitude: low / 65535, weakMagnitude: high / 65535,
      }).catch(() => {});
    }
  }

  // -------------------------------------------------------------------------------------------------- send side
  let seq = 0;
  function sendSnapshot(eventBytes) {
    const ch = channels.pad;
    if (!ch || ch.readyState !== 'open' || ch.bufferedAmount > 65536) return;
    const out = new Uint8Array(5 + eventBytes.length);
    const v = new DataView(out.buffer);
    out[0] = 1;
    seq = (seq + 1) >>> 0;
    v.setUint32(1, seq, true);
    out.set(eventBytes, 5);
    ch.send(out);
  }

  function sendEvent(eventBytes) {
    const ch = channels.input;
    if (!ch || ch.readyState !== 'open') return;
    const out = new Uint8Array(1 + eventBytes.length);
    out[0] = 2;
    out.set(eventBytes, 1);
    ch.send(out);
  }

  function sendLiveBitrate(kbps) {
    const ch = channels.input;
    if (!ch || ch.readyState !== 'open') return false;
    const out = new Uint8Array(5);
    const v = new DataView(out.buffer);
    out[0] = 4;
    v.setUint32(1, Math.round(kbps) >>> 0, true);
    ch.send(out);
    return true;
  }

  function sendRefreshKeyframe() {
    const ch = channels.input;
    if (!ch || ch.readyState !== 'open') return false;
    ch.send(new Uint8Array([5]));
    return true;
  }

  function sendAlive() {
    const ch = channels.pad;
    if (ch && ch.readyState === 'open' && ch.bufferedAmount < 65536) ch.send(new Uint8Array([0]));
  }

  // Controllers reach the PC: a stream with "Controls on this screen", and no menu open.
  function inputOn() {
    return streaming && current && current.input && $('menu').hidden;
  }
  // Keyboard and mouse reach the PC too: someone chose them (see the rule at the top).
  function keysOn() {
    return inputOn() && settingOn('keyboard');
  }
  function connected() {
    return !!pc && pc.connectionState === 'connected';
  }

  // ------------------------------------------------------------------------------------------------- gamepads
  const BTN = { A: 1, B: 2, X: 4, Y: 8, LB: 16, RB: 32, BACK: 64, START: 128, GUIDE: 256, LS: 512, RS: 1024,
    UP: 2048, DOWN: 4096, LEFT: 8192, RIGHT: 16384 };
  // Standard Gamepad API layout, button index -> StreamDeck bit. 6 and 7 are the analog triggers.
  const BUTTON_BITS = [BTN.A, BTN.B, BTN.X, BTN.Y, BTN.LB, BTN.RB, 0, 0, BTN.BACK, BTN.START, BTN.LS, BTN.RS,
    BTN.UP, BTN.DOWN, BTN.LEFT, BTN.RIGHT, BTN.GUIDE];

  let activeIndex = null;
  let lastPadKey = {};
  let hadPad = false;
  let padNeutralRetries = 0;
  let nextPadNeutralAt = 0;
  let chordSuppressed = 0;

  function readPad(p) {
    let buttons = 0;
    for (let i = 0; i < BUTTON_BITS.length && i < p.buttons.length; i++) {
      if (BUTTON_BITS[i] && p.buttons[i].pressed) buttons |= BUTTON_BITS[i];
    }
    const axis = (i) => Math.max(-32768, Math.min(32767, Math.round((p.axes[i] || 0) * 32767)));
    const trigger = (i) => (p.buttons[i] ? Math.round(Math.max(0, Math.min(1, p.buttons[i].value)) * 255) : 0);
    return { buttons: buttons, lx: axis(0), ly: axis(1), rx: axis(2), ry: axis(3), lt: trigger(6), rt: trigger(7) };
  }

  function padKey(s) {
    // Sticks resting near the middle are the same state, so a drifting stick does not steal "active".
    const q = (a) => (Math.abs(a) < 4000 ? 0 : a >> 10);
    return [s.buttons, q(s.lx), q(s.ly), q(s.rx), q(s.ry), s.lt >> 4, s.rt >> 4].join(',');
  }

  function activePad() {
    const pads = navigator.getGamepads ? navigator.getGamepads() : [];
    return activeIndex !== null ? pads[activeIndex] || null : null;
  }

  function encodePad(s) {
    const out = new Uint8Array(15);
    const v = new DataView(out.buffer);
    out[0] = 1;
    v.setUint32(1, s.buttons >>> 0, true);
    v.setInt16(5, s.lx, true);
    v.setInt16(7, s.ly, true);
    v.setInt16(9, s.rx, true);
    v.setInt16(11, s.ry, true);
    out[13] = s.lt;
    out[14] = s.rt;
    return out;
  }

  const NEUTRAL = { buttons: 0, lx: 0, ly: 0, rx: 0, ry: 0, lt: 0, rt: 0 };
  let lastSentPad = '';
  let lastPadSentAt = 0;
  let comboSince = 0;
  let menuPadPrev = 0;
  let menuRepeatAt = 0;
  let lastPadButtons = 0;
  let padSuppress = false; // after the menu closes: a resting pad until every button is let go

  function releasePad(now) {
    activeIndex = null;
    comboSince = 0;
    chordSuppressed = 0;
    menuPadPrev = 0;
    if (current && current.input) sendSnapshot(encodePad(NEUTRAL));
    padNeutralRetries = 2;
    nextPadNeutralAt = now + 50;
    hadPad = false;
    lastPadKey = {};
    lastPadButtons = 0;
    lastSentPad = '';
    lastPadSentAt = now;
  }

  window.addEventListener('gamepaddisconnected', (e) => {
    if (activeIndex === null || e.gamepad.index === activeIndex) releasePad(performance.now());
  });

  function pollPads(now) {
    const pads = navigator.getGamepads ? navigator.getGamepads() : [];
    let state = null;
    for (let i = 0; i < pads.length; i++) {
      const p = pads[i];
      if (!p || !p.connected) continue;
      const s = readPad(p);
      const key = padKey(s);
      // The pad that changed last is the one being played.
      if (lastPadKey[i] !== undefined && lastPadKey[i] !== key && key !== padKey(NEUTRAL)) activeIndex = i;
      if (activeIndex === null) activeIndex = i;
      lastPadKey[i] = key;
      if (i === activeIndex) state = s;
    }
    if (streaming && current && current.input && $('menu').hidden && SETTINGS.touchMode.value === 'gamepad') {
      state = state || Object.assign({}, NEUTRAL);
      state.buttons |= virtualState.buttons;
      ['lx', 'ly', 'rx', 'ry', 'lt', 'rt'].forEach((key) => { if (virtualState[key]) state[key] = virtualState[key]; });
    }
    if (!state) {
      if (hadPad) releasePad(now);
      if (padNeutralRetries > 0 && now >= nextPadNeutralAt) {
        if (current && current.input) sendSnapshot(encodePad(NEUTRAL));
        padNeutralRetries--;
        nextPadNeutralAt = now + 50;
      }
      return;
    }
    hadPad = true;
    padNeutralRetries = 0;
    lastPadButtons = state.buttons;

    // Hold LB + RB + View for a moment: the menu, on any screen.
    const combo = BTN.LB | BTN.RB | BTN.BACK;
    if ((state.buttons & combo) === combo) {
      chordSuppressed |= combo;
      if (!comboSince) comboSince = now;
      if (now - comboSince >= 600 && comboSince !== -1) {
        comboSince = -1;
        if (streaming) toggleMenu();
      }
    } else {
      comboSince = 0;
    }

    chordSuppressed &= state.buttons;
    let outState = chordSuppressed ? Object.assign({}, state, { buttons: state.buttons & ~chordSuppressed }) : state;
    if (!$('menu').hidden || !streaming) {
      menuWithPad(state, now);
      outState = NEUTRAL;
    } else if (padSuppress) {
      // The B or A that closed the menu is not the game's.
      if (state.buttons) outState = NEUTRAL; else padSuppress = false;
    }
    if (!(current && current.input)) return;
    const key = padKey(outState) + '|' + outState.lx + ',' + outState.ly + ',' + outState.rx + ',' + outState.ry;
    if (key !== lastSentPad || now - lastPadSentAt > 100) {
      sendSnapshot(encodePad(outState));
      lastSentPad = key;
      lastPadSentAt = now;
    }
  }

  // Menus and the screens with a controller, like a remote: D-pad or stick moves (and changes settings left and right),
  // A presses, B goes back.
  function menuWithPad(s, now) {
    let dir = null;
    if (s.buttons & BTN.UP || s.ly < -20000) dir = 'up';
    else if (s.buttons & BTN.DOWN || s.ly > 20000) dir = 'down';
    else if (s.buttons & BTN.LEFT || s.lx < -20000) dir = 'left';
    else if (s.buttons & BTN.RIGHT || s.lx > 20000) dir = 'right';
    const pressed = s.buttons & ~menuPadPrev;
    menuPadPrev = s.buttons;
    const scope = uiScope();
    if (!scope) return;
    if (dir && now >= menuRepeatAt) {
      navigate(scope, dir);
      menuRepeatAt = now + 220;
    } else if (!dir) {
      menuRepeatAt = 0;
    }
    if (pressed & BTN.A) activate(scope);
    if (pressed & BTN.B) goBack(scope);
  }

  // ------------------------------------------------------------------------------------------- keyboard
  // KeyboardEvent.code -> Linux key code (input-event-codes.h).
  const KEYS = {
    Escape: 1, Digit1: 2, Digit2: 3, Digit3: 4, Digit4: 5, Digit5: 6, Digit6: 7, Digit7: 8, Digit8: 9, Digit9: 10,
    Digit0: 11, Minus: 12, Equal: 13, Backspace: 14, Tab: 15, KeyQ: 16, KeyW: 17, KeyE: 18, KeyR: 19, KeyT: 20,
    KeyY: 21, KeyU: 22, KeyI: 23, KeyO: 24, KeyP: 25, BracketLeft: 26, BracketRight: 27, Enter: 28, ControlLeft: 29,
    KeyA: 30, KeyS: 31, KeyD: 32, KeyF: 33, KeyG: 34, KeyH: 35, KeyJ: 36, KeyK: 37, KeyL: 38, Semicolon: 39,
    Quote: 40, Backquote: 41, ShiftLeft: 42, Backslash: 43, KeyZ: 44, KeyX: 45, KeyC: 46, KeyV: 47, KeyB: 48,
    KeyN: 49, KeyM: 50, Comma: 51, Period: 52, Slash: 53, ShiftRight: 54, NumpadMultiply: 55, AltLeft: 56,
    Space: 57, CapsLock: 58, F1: 59, F2: 60, F3: 61, F4: 62, F5: 63, F6: 64, F7: 65, F8: 66, F9: 67, F10: 68,
    NumLock: 69, ScrollLock: 70, Numpad7: 71, Numpad8: 72, Numpad9: 73, NumpadSubtract: 74, Numpad4: 75,
    Numpad5: 76, Numpad6: 77, NumpadAdd: 78, Numpad1: 79, Numpad2: 80, Numpad3: 81, Numpad0: 82,
    NumpadDecimal: 83, IntlBackslash: 86, F11: 87, F12: 88, NumpadEnter: 96, ControlRight: 97, NumpadDivide: 98,
    PrintScreen: 99, AltRight: 100, Home: 102, ArrowUp: 103, PageUp: 104, ArrowLeft: 105, ArrowRight: 106,
    End: 107, ArrowDown: 108, PageDown: 109, Insert: 110, Delete: 111, Pause: 119, MetaLeft: 125, MetaRight: 126,
    ContextMenu: 127,
  };
  // A TV remote's own Back key (Android TV and others, LG webOS, Samsung Tizen): never sent to the PC.
  function isRemoteBack(e) {
    return e.key === 'GoBack' || e.key === 'BrowserBack' || e.keyCode === 461 || e.keyCode === 10009;
  }
  // Keys only TV remotes have: Back, the four colour keys (webOS 403-406, Tizen 403-406 too), the channel keys.
  function isTvOnlyKey(e) {
    return isRemoteBack(e) || (e.keyCode >= 403 && e.keyCode <= 406) || e.keyCode === 427 || e.keyCode === 428
      || e.key === 'ColorF0Red' || e.key === 'ColorF1Green' || e.key === 'ColorF2Yellow' || e.key === 'ColorF3Blue';
  }

  // What a key means for the page: 'up', 'down', 'left', 'right', 'enter', 'back', or null. Remotes that leave
  // `key` unset still give the old keyCode.
  function navKey(e) {
    if (isRemoteBack(e)) return 'back';
    const k = e.key && e.key !== 'Unidentified' ? e.key : null;
    const c = e.keyCode;
    if (k === 'ArrowUp' || k === 'Up' || (!k && c === 38)) return 'up';
    if (k === 'ArrowDown' || k === 'Down' || (!k && c === 40)) return 'down';
    if (k === 'ArrowLeft' || k === 'Left' || (!k && c === 37)) return 'left';
    if (k === 'ArrowRight' || k === 'Right' || (!k && c === 39)) return 'right';
    if (k === 'Enter' || k === 'Accept' || (!k && c === 13)) return 'enter';
    if (k === 'Escape' || k === 'Esc' || (!k && c === 27)) return 'back';
    return null;
  }
  // A digit key: '0'..'9' or null (the top row, the number pad, or a remote's number keys).
  function digitKey(e) {
    if (e.ctrlKey || e.altKey || e.metaKey) return null;
    if (e.key && e.key !== 'Unidentified') return /^[0-9]$/.test(e.key) ? e.key : null;
    if (e.keyCode >= 48 && e.keyCode <= 57) return String(e.keyCode - 48);
    if (e.keyCode >= 96 && e.keyCode <= 105) return String(e.keyCode - 96);
    return null;
  }
  // Keys a remote never has: they show a keyboard is in hand.
  function isTypingKey(e) {
    return /^Key[A-Z]$|^F[0-9]+$|^Space$|^Tab$|^Shift|^Control|^Alt|^Meta/.test(e.code || '');
  }

  const heldKeys = new Set();

  function encodeKey(code, pressed) {
    return new Uint8Array([3, code & 255, code >> 8, pressed ? 1 : 0]);
  }

  // Capture phase on the window: the page decides before any element does what a key means.
  window.addEventListener('keydown', (e) => {
    if (e.target === $('oskInput') || $('virtualPad').contains(e.target)) return;
    if (streaming && $('menu').hidden && e.code === 'F3') { e.preventDefault(); if (!e.repeat) $('toggleStats').click(); return; }
    if (isTvOnlyKey(e)) noticeRemote();
    if (streaming && $('menu').hidden) {
      playingKey(e);
      return;
    }
    const scope = uiScope();
    if (!scope) return;
    const menuOpen = scope === $('menu');
    if (menuOpen && e.ctrlKey && e.shiftKey && e.code === 'KeyM') {
      e.preventDefault();
      if (!e.repeat) closeMenu();
      return;
    }
    if (scope === $('pair') && e.target === $('pairCodeInput')) return;
    if (scope === $('pair') && pairKey(e)) return;
    const k = navKey(e);
    if (k === 'back') {
      if (e.repeat) {
        if (menuOpen) e.preventDefault();
        return;
      }
      if (goBack(scope)) {
        e.preventDefault();
        backHandledAt = performance.now();
      }
    } else if (k === 'up' || k === 'down' || k === 'left' || k === 'right') {
      e.preventDefault();
      navigate(scope, k);
    } else if (k === 'enter' && !ensureFocus(scope)) {
      e.preventDefault();
    }
  }, true);

  function pairKey(e) {
    const d = digitKey(e);
    if (d !== null) {
      e.preventDefault();
      if (!e.repeat) typeDigit(d);
      return true;
    }
    if (e.key === 'Backspace' || e.key === 'Delete' || (navKey(e) === 'back' && code)) {
      e.preventDefault();
      eraseDigit();
      backHandledAt = performance.now();
      return true;
    }
    return false;
  }

  let escDownAt = 0;

  // A key while the picture shows (connected or not yet).
  function playingKey(e) {
    const k = navKey(e);
    const keys = keysOn();
    const soundWasBlocked = soundBlocked();
    if (k !== 'back') unlockSound();
    // The menu: the remote's Back, Ctrl + Shift + M, and Esc unless it is a keyboard's that reaches the game.
    if (isRemoteBack(e) || (e.ctrlKey && e.shiftKey && e.code === 'KeyM') || (k === 'back' && !(keys && connected()))) {
      e.preventDefault();
      backHandledAt = performance.now();
      if (!e.repeat) openMenu();
      return;
    }
    if (keys) {
      const keyCode = KEYS[e.code];
      if (!keyCode) return;
      e.preventDefault();
      // Esc held for a second opens the menu after all: a remote whose Back is Esc is never stuck in the game.
      if (keyCode === KEYS.Escape && !e.repeat) escDownAt = performance.now();
      if (keyCode === KEYS.Escape && e.repeat && heldKeys.has(keyCode) && performance.now() - escDownAt > 900) {
        openMenu();
        return;
      }
      if (e.repeat || heldKeys.has(keyCode)) return;
      heldKeys.add(keyCode);
      sendEvent(encodeKey(keyCode, true));
      return;
    }
    // Keys stay on this screen.
    if (k === 'enter') {
      e.preventDefault();
      if (e.repeat) return;
      if (soundWasBlocked && !soundBlocked()) toast('Sound on.', 2000);
      else openMenu();
    } else if (k) {
      e.preventDefault();
      wakeUi();
      hint('OK or Back opens the menu.');
    } else if (isTypingKey(e) && current && current.input && !settingLocked('keyboard')) {
      hint('Keyboard stays on this screen. Turn on Keyboard and mouse in the menu.');
    }
  }

  document.addEventListener('keyup', (e) => {
    const keyCode = KEYS[e.code];
    if (!keyCode || !heldKeys.has(keyCode)) return;
    if (!$('virtualPad').contains(e.target)) e.preventDefault();
    heldKeys.delete(keyCode);
    sendEvent(encodeKey(keyCode, false));
  });

  function releaseEverything() {
    heldKeys.forEach((keyCode) => sendEvent(encodeKey(keyCode, false)));
    heldKeys.clear();
    if (mouseButtons) {
      mouseButtons = 0;
      sendMouse(0, 0, 0, null);
    }
  }
  window.addEventListener('blur', releaseEverything);

  // --------------------------------------------------------------------------------------------------- mouse
  let mouseButtons = 0;
  let pendingAt = null;
  let pendingDx = 0;
  let pendingDy = 0;
  let wheelAccum = 0;

  function encodeMouse(dx, dy, wheel, buttons, at) {
    const out = new Uint8Array(at ? 11 : 7);
    const v = new DataView(out.buffer);
    out[0] = 2;
    v.setInt16(1, dx, true);
    v.setInt16(3, dy, true);
    v.setInt8(5, wheel);
    out[6] = buttons;
    if (at) {
      v.setUint16(7, at[0], true);
      v.setUint16(9, at[1], true);
    }
    return out;
  }

  function sendMouse(dx, dy, wheel, at) {
    sendEvent(encodeMouse(dx, dy, wheel, mouseButtons, at));
  }

  // Where in the picture a point on the page is, 0..65535 each way, or null outside it (letterbox bars in fit/safe).
  function pictureAt(clientX, clientY) {
    const vw = video.videoWidth;
    const vh = video.videoHeight;
    if (!vw || !vh) return null;
    const r = video.getBoundingClientRect();
    if (SETTINGS.fit.value === 'stretch') {
      return [Math.round(Math.max(0, Math.min(1, (clientX - r.left) / r.width)) * 65535),
        Math.round(Math.max(0, Math.min(1, (clientY - r.top) / r.height)) * 65535)];
    }
    const scale = SETTINGS.fit.value === 'fill'
      ? Math.max(r.width / vw, r.height / vh)
      : Math.min(r.width / vw, r.height / vh);
    const w = vw * scale;
    const h = vh * scale;
    const x = (clientX - r.left - (r.width - w) / 2) / w;
    const y = (clientY - r.top - (r.height - h) / 2) / h;
    if (x < 0 || x > 1 || y < 0 || y > 1) return null;
    return [Math.min(65535, Math.round(x * 65535)), Math.min(65535, Math.round(y * 65535))];
  }

  function locked() {
    return document.pointerLockElement === video;
  }

  video.addEventListener('pointermove', (e) => {
    wakeUi();
    if (!keysOn()) return;
    if (locked()) {
      pendingDx += e.movementX || 0;
      pendingDy += e.movementY || 0;
    } else {
      const at = pictureAt(e.clientX, e.clientY);
      if (at) pendingAt = at;
    }
  });

  function onButton(e, down) {
    if (!keysOn()) return;
    e.preventDefault();
    video.focus();
    if (!locked()) {
      const at = pictureAt(e.clientX, e.clientY);
      if (!at && down) return;
      if (at) pendingAt = at;
    }
    flushMouse();
    mouseButtons = e.buttons & 31;
    sendMouse(0, 0, 0, locked() ? null : pendingAt);
    pendingAt = null;
  }
  const activePointers = new Set();
  video.addEventListener('pointerdown', (e) => {
    activePointers.add(e.pointerId);
    const soundWasBlocked = soundBlocked();
    unlockSound();
    wakeUi();
    try { video.setPointerCapture(e.pointerId); } catch (err) { /* pointer gone already */ }
    if (!keysOn()) {
      if (streaming && $('menu').hidden && e.button === 0 && !(soundWasBlocked && !soundBlocked())) {
        e.preventDefault();
        openMenu();
      }
      return;
    }
    onButton(e, true);
  });
  video.addEventListener('pointerup', (e) => { activePointers.delete(e.pointerId); onButton(e, false); });
  function cancelPointer(e) {
    if (!activePointers.delete(e.pointerId)) return;
    try { if (video.hasPointerCapture && video.hasPointerCapture(e.pointerId)) video.releasePointerCapture(e.pointerId); } catch (_) {}
    if (activePointers.size === 0) {
      pendingDx = 0; pendingDy = 0; pendingAt = null; mouseButtons = 0;
      if (keysOn()) { sendMouse(0, 0, 0, null); sendSnapshot(encodeHeld()); }
    }
  }
  video.addEventListener('pointercancel', cancelPointer);
  video.addEventListener('lostpointercapture', cancelPointer);
  function releaseInput() {
    if (hadPad) releasePad(performance.now());
    activePointers.clear();
    mouseButtons = 0; heldKeys.clear(); pendingDx = 0; pendingDy = 0; pendingAt = null;
    if (streaming && inputOn()) sendSnapshot(encodeHeld());
  }
  window.addEventListener('blur', releaseInput);
  document.addEventListener('visibilitychange', () => { if (document.hidden) releaseInput(); });
  video.addEventListener('contextmenu', (e) => e.preventDefault());
  video.addEventListener('wheel', (e) => {
    if (!keysOn()) return;
    e.preventDefault();
    const scale = e.deltaMode === 1 ? 33 : e.deltaMode === 2 ? 400 : 1;
    wheelAccum += e.deltaY * scale;
  }, { passive: false });

  function flushMouse() {
    let notches = 0;
    if (Math.abs(wheelAccum) >= 100) {
      notches = Math.max(-127, Math.min(127, Math.trunc(wheelAccum / 100)));
      wheelAccum -= notches * 100;
    }
    if (pendingDx || pendingDy) {
      while (pendingDx || pendingDy) {
        const dx = Math.max(-32768, Math.min(32767, pendingDx));
        const dy = Math.max(-32768, Math.min(32767, pendingDy));
        pendingDx -= dx;
        pendingDy -= dy;
        sendMouse(dx, dy, -notches, null);
        notches = 0;
      }
    } else if (pendingAt || notches) {
      sendMouse(0, 0, -notches, pendingAt);
    }
    pendingAt = null;
  }

  // ------------------------------------------------------------------------------------------------------- loop
  let lastAlive = 0;
  let lastHeld = 0;

  function encodeHeld() {
    const keys = Array.from(heldKeys).slice(0, 12);
    const out = new Uint8Array(2 + keys.length * 2);
    out[0] = 4;
    out[1] = mouseButtons;
    keys.forEach((k, i) => { out[2 + i * 2] = k & 255; out[3 + i * 2] = k >> 8; });
    return out;
  }

  function tick() {
    const now = performance.now();
    pollPads(now);
    if (!streaming) return;
    if (inputOn()) {
      flushMouse();
      if (now - lastHeld >= 100) {
        sendSnapshot(encodeHeld());
        lastHeld = now;
      }
    }
    if (now - lastAlive >= 250) {
      sendAlive();
      lastAlive = now;
    }
  }
  setInterval(tick, 4);

  // -------------------------------------------------------------------------------------------------------- menu
  let soundOn = true;

  function soundBlocked() {
    return streaming && !!current && current.audio && soundOn && video.muted;
  }
  function unlockSound() {
    if (!soundBlocked()) return;
    video.muted = false;
    const p = video.play();
    if (p && p.catch) p.catch(() => { video.muted = true; video.play().catch(() => {}); });
  }

  function formatMbpsShort(kbps) {
    const mbps = kbps / 1000;
    return (Math.round(mbps) === mbps ? String(mbps) : mbps.toFixed(1)) + 'M';
  }

  function renderLiveBitrate() {
    const el = $('liveBitrate');
    if (!el) return;
    const s = SETTINGS.kbps;
    const i = optionIndex(s, s.value);
    el.querySelector('.text').textContent = optionLabel('kbps');
    const arrows = el.querySelectorAll('[data-step]');
    if (arrows.length === 2) {
      arrows[0].classList.toggle('end', i <= 0);
      arrows[1].classList.toggle('end', i >= s.options.length - 1);
    }
    const auto = $('liveBitrateAuto');
    if (streaming && hostRate.max > 0 && hostRate.applied > 0 && hostRate.applied < hostRate.max) {
      auto.textContent = '(auto ' + formatMbpsShort(hostRate.applied) + ')';
      auto.hidden = false;
    } else {
      auto.textContent = '';
      auto.hidden = true;
    }
  }

  function stepLiveBitrate(delta, wrap) {
    const s = SETTINGS.kbps;
    const n = s.options.length;
    const i = optionIndex(s, s.value);
    const next = wrap ? (i + delta + n) % n : Math.max(0, Math.min(n - 1, i + delta));
    const val = s.options[next][0];
    setSetting('kbps', val);
    const num = Number(val);
    if (current) current.kbps = num;
    hostRate = { applied: num, max: num };
    sendLiveBitrate(num);
    renderLiveBitrate();
    renderMenuStreamMeta();
  }

  function renderMenuStreamMeta() {
    const el = $('menuStreamMeta');
    if (!el) return;
    if (!current) {
      el.textContent = '';
      return;
    }
    const codec = videoName || 'H.264';
    const rateText = hostRate.max > 0 && hostRate.applied > 0 && hostRate.applied < hostRate.max
      ? formatMbpsShort(hostRate.applied) + ' of ' + formatMbpsShort(hostRate.max)
      : formatMbpsShort(current.kbps);
    el.textContent = current.width + '×' + current.height + ' · ' + current.fps + ' fps · ' + codec + ' · ' + rateText;
  }

  function openMenu() {
    const menu = $('menu');
    if (!streaming || !menu.hidden) return;
    releaseEverything();
    resetVirtual(); updateTouchUI();
    if (document.pointerLockElement && document.exitPointerLock) document.exitPointerLock();
    menuPadPrev = lastPadButtons;
    if (!isWaiting) toast('', 0);
    showMenuPage('main');
    menu.hidden = false;
    updateTouchUI();
    renderMenu();
    focusEl($('resume'));
  }
  function closeMenu() {
    if ($('menu').hidden) return;
    if (!$('menuQuality').hidden) restoreQuality();
    $('menu').hidden = true;
    updateTouchUI();
    padSuppress = true;
    video.focus();
  }
  function toggleMenu() {
    if ($('menu').hidden) openMenu(); else closeMenu();
  }

  function showMenuPage(name) {
    $('menuMain').hidden = name !== 'main';
    $('menuQuality').hidden = name !== 'quality';
    $('menuTitle').textContent = name === 'quality' ? 'Quality & resolution' : 'StreamDeck';
  }

  function setRow(id, text, on) {
    const el = $(id);
    el.querySelector('.text').textContent = text;
    if (on !== undefined) el.setAttribute('aria-pressed', String(!!on));
  }

  function renderMenu() {
    const withInput = !!(current && current.input);
    $('sound').hidden = !(current && current.audio);
    setRow('sound', soundOn ? (video.muted ? 'Press OK' : 'On') : 'Off', soundOn);
    setRow('toggleStats', statsMode.charAt(0).toUpperCase() + statsMode.slice(1), statsMode !== 'off');
    setRow('quality', optionLabel('resolution') + ' · ' + SETTINGS.fps.value + ' fps');
    renderLiveBitrate();
    renderSetting('fit');
    renderMenuStreamMeta();
    $('menuKeyboard').hidden = !withInput;
    $('lockMouse').hidden = !withInput || !settingOn('keyboard') || !video.requestPointerLock;
    $('fullscreen').hidden = !document.documentElement.requestFullscreen;
    setRow('fullscreen', document.fullscreenElement ? 'On' : 'Off', !!document.fullscreenElement);
    ensureFocus($('menu'));
  }

  function keyboardChanged() {
    if (!settingOn('keyboard')) {
      releaseEverything();
      if (document.pointerLockElement && document.exitPointerLock) document.exitPointerLock();
    }
    if (!$('menu').hidden) renderMenu();
  }

  $('resume').addEventListener('click', closeMenu);
  $('menuButton').addEventListener('click', toggleMenu);
  $('stop').addEventListener('click', stopStream);
  $('liveBitrate').addEventListener('click', (e) => {
    const arrow = e.target && e.target.closest ? e.target.closest('[data-step]') : null;
    stepLiveBitrate(arrow ? Number(arrow.getAttribute('data-step')) : 1, !arrow);
  });
  $('refreshPicture').addEventListener('click', () => {
    const sent = sendRefreshKeyframe();
    closeMenu();
    toast(sent ? 'Refreshing picture…' : 'Stream is still connecting.', 2200);
  });
  $('sound').addEventListener('click', () => {
    if (soundBlocked()) {
      unlockSound();
      renderMenu();
      return;
    }
    soundOn = !soundOn;
    video.muted = !soundOn;
    if (soundOn) {
      const p = video.play();
      if (p && p.catch) p.catch(() => { video.muted = true; video.play().catch(() => {}); });
    }
    renderMenu();
  });
  $('fullscreen').addEventListener('click', () => {
    const done = () => { if (!$('menu').hidden) renderMenu(); };
    try {
      const result = document.fullscreenElement && document.exitFullscreen ? document.exitFullscreen() :
        document.documentElement.requestFullscreen ? document.documentElement.requestFullscreen() : null;
      if (result && result.then) result.then(done, done); else done();
    } catch (_) { done(); }
  });
  $('lockMouse').addEventListener('click', () => {
    if (!video.requestPointerLock) return;
    closeMenu();
    try {
      const p = video.requestPointerLock({ unadjustedMovement: true });
      if (p && p.catch) p.catch(() => { try { video.requestPointerLock(); } catch (_) {} });
    } catch (e) {
      try { video.requestPointerLock(); } catch (_) {}
    }
    toast('Esc gives the mouse back.', 3000);
  });
  $('toggleStats').addEventListener('click', () => {
    statsMode = ['off', 'compact', 'detailed'][(['off', 'compact', 'detailed'].indexOf(statsMode) + 1) % 3];
    store.set('setting.statsMode', statsMode);
    updateStatsMode();
    renderMenu();
  });

  // The Quality page: resolution/fps changes reconnect on Apply; bitrate-only changes apply live with zero reconnect.
  let qualityBefore = null;
  const QUALITY = ['resolution', 'fps', 'kbps'];
  $('quality').addEventListener('click', () => {
    qualityBefore = {};
    QUALITY.forEach((name) => { qualityBefore[name] = SETTINGS[name].value; });
    showMenuPage('quality');
    focusEl(defaultFocus($('menu')));
  });
  function restoreQuality() {
    if (qualityBefore) QUALITY.forEach((name) => setSetting(name, qualityBefore[name]));
    qualityBefore = null;
  }
  function leaveQuality() {
    restoreQuality();
    showMenuPage('main');
    renderMenu();
    focusEl($('quality'));
  }
  $('qualityBack').addEventListener('click', leaveQuality);
  $('applyQuality').addEventListener('click', () => {
    const want = wantedSettings();
    const prev = qualityBefore;
    qualityBefore = null;
    const sameRes = prev && prev.resolution === SETTINGS.resolution.value;
    const sameFps = prev && prev.fps === SETTINGS.fps.value;
    if (sameRes && sameFps) {
      if (current && want.kbps !== current.kbps) {
        current.kbps = want.kbps;
        hostRate = { applied: want.kbps, max: want.kbps };
        sendLiveBitrate(want.kbps);
        renderLiveBitrate();
        renderMenuStreamMeta();
        showMenuPage('main');
        renderMenu();
        focusEl($('quality'));
        toast('Bitrate updated to ' + optionLabel('kbps') + '.', 2200);
        return;
      }
      showMenuPage('main');
      renderMenu();
      focusEl($('quality'));
      return;
    }
    restartStream();
  });

  let idleTimer = 0;
  function showMenuButton() {
    $('menuButton').hidden = false;
    wakeUi();
  }
  function wakeUi() {
    document.body.classList.remove('idle');
    clearTimeout(idleTimer);
    idleTimer = setTimeout(() => document.body.classList.add('idle'), 2500);
  }

  // ----------------------------------------------------------------------------------------------------- TV remote
  function uiScope() {
    if (!$('menu').hidden) return $('menu');
    for (let i = 0; i < screens.length; i++) if (!$(screens[i]).hidden) return $(screens[i]);
    return null;
  }

  function focusables(scope) {
    return Array.prototype.filter.call(scope.querySelectorAll('button'),
      (el) => !el.disabled && el.getClientRects().length > 0);
  }

  function defaultFocus(scope) {
    let first = null;
    if (scope.id === 'loading') first = $('retryNow');
    else if (scope.id === 'pair') first = codeAsked ? $('pad1') : $('askCode');
    else if (scope.id === 'home') first = $('start');
    else if (scope.id === 'menu') first = !$('menuQuality').hidden ? $('menuQuality').querySelector('button') : $('resume');
    const items = focusables(scope);
    return first && items.indexOf(first) >= 0 ? first : items[0] || null;
  }

  function focusEl(el) {
    if (!el) return;
    el.focus();
    try { el.scrollIntoView({ block: 'nearest', inline: 'nearest' }); } catch (e) { /* old browser */ }
  }

  function ensureFocus(scope) {
    if (focusables(scope).indexOf(document.activeElement) >= 0) return true;
    focusEl(defaultFocus(scope));
    return false;
  }

  function nearest(from, rects, dir) {
    let best = -1;
    let bestScore = Infinity;
    const slack = 2;
    for (let i = 0; i < rects.length; i++) {
      const r = rects[i];
      let along;
      let side;
      if (dir === 'down' || dir === 'up') {
        along = dir === 'down' ? r.top - from.bottom : from.top - r.bottom;
        side = r.right > from.left && r.left < from.right ? 0
          : Math.abs((r.left + r.right) / 2 - (from.left + from.right) / 2);
      } else {
        along = dir === 'right' ? r.left - from.right : from.left - r.right;
        side = r.bottom > from.top && r.top < from.bottom ? 0
          : Math.abs((r.top + r.bottom) / 2 - (from.top + from.bottom) / 2);
      }
      if (along < -slack) continue;
      const score = Math.max(0, along) + side * 2;
      if (score < bestScore) {
        bestScore = score;
        best = i;
      }
    }
    return best;
  }

  function navigate(scope, dir) {
    const at = document.activeElement;
    if (!ensureFocus(scope)) return;
    if (at.getAttribute('data-live-bitrate') && (dir === 'left' || dir === 'right')) {
      stepLiveBitrate(dir === 'left' ? -1 : 1, false);
      return;
    }
    const name = at.getAttribute('data-setting');
    if (name && (dir === 'left' || dir === 'right')) {
      stepSetting(name, dir === 'left' ? -1 : 1, false);
      return;
    }
    if ((at.id === 'sound' || at.id === 'toggleStats' || at.id === 'fullscreen') && (dir === 'left' || dir === 'right')) {
      at.click();
      return;
    }
    const items = focusables(scope).filter((el) => el !== at);
    const i = nearest(at.getBoundingClientRect(), items.map((el) => el.getBoundingClientRect()), dir);
    if (i >= 0) focusEl(items[i]);
  }

  function activate(scope) {
    if (ensureFocus(scope)) document.activeElement.click();
  }

  function goBack(scope) {
    if (scope === $('menu')) {
      if (!$('menuQuality').hidden) leaveQuality(); else closeMenu();
      return true;
    }
    if (scope === $('pair') && code) {
      eraseDigit();
      return true;
    }
    return false;
  }

  let backHandledAt = 0;
  function armBackTrap() {
    if (!window.history || !history.pushState) return;
    if (!(history.state && history.state.streamdeck)) history.pushState({ streamdeck: true }, '');
  }
  window.addEventListener('popstate', () => {
    if (!streaming) return;
    if (performance.now() - backHandledAt > 500) {
      const scope = uiScope();
      if (scope) goBack(scope); else openMenu();
    }
    armBackTrap();
  });

  // --------------------------------------------------------------------------------------------------- stats
  let statsMode = store.get('setting.statsMode', null);
  if (['off', 'compact', 'detailed'].indexOf(statsMode) < 0) {
    statsMode = store.get('stats', false) ? 'compact' : 'off';
    store.set('setting.statsMode', statsMode);
  }
  function updateStatsMode() { $('stats').hidden = !streaming || statsMode === 'off'; $('stats').setAttribute('data-mode', statsMode); }
  let lastStats = null;
  let lastSound = null;
  let videoName = '';

  function bufferMs(s, last) {
    const emitted = (s.jitterBufferEmittedCount || 0) - (last ? last.jitterBufferEmittedCount || 0 : 0);
    return emitted > 0 ? ((s.jitterBufferDelay || 0) - (last ? last.jitterBufferDelay || 0 : 0)) / emitted * 1000 : 0;
  }

  function sendStats(v, last, a, lastA) {
    const ch = channels.input;
    if (!ch || ch.readyState !== 'open' || ch.bufferedAmount > 65536) return;
    const u32 = (x) => Math.min(Math.max(Math.round(x || 0), 0), 0xffffffff);
    const u16 = (x) => Math.min(Math.max(Math.round(x || 0), 0), 0xffff);
    const buffer = bufferMs(v, last);
    const out = new DataView(new ArrayBuffer(a ? 51 : 29));
    out.setUint8(0, 3);
    out.setUint16(1, u16(v.framesPerSecond), true);
    [v.framesDecoded, v.framesDropped, v.freezeCount, (v.totalFreezesDuration || 0) * 1000, (v.totalDecodeTime || 0) * 1000]
      .forEach((x, i) => out.setUint32(3 + i * 4, u32(x), true));
    out.setUint16(23, u16(buffer), true);
    out.setUint32(25, u32(v.packetsLost), true);
    if (a) {
      const stretched = (a.insertedSamplesForDeceleration || 0) + (a.removedSamplesForAcceleration || 0);
      [a.totalSamplesReceived, a.concealedSamples, a.concealmentEvents, stretched]
        .forEach((x, i) => out.setUint32(29 + i * 4, u32(x), true));
      out.setUint16(45, u16(bufferMs(a, lastA)), true);
      out.setUint32(47, u32(a.packetsLost), true);
    }
    ch.send(out.buffer);
  }

  const sparkValues = [];
  function drawSpark(value) {
    sparkValues.push(value || 0); if (sparkValues.length > 24) sparkValues.shift();
    const svg = $('statsSpark'); while (svg.firstChild) svg.removeChild(svg.firstChild);
    sparkValues.forEach((v, i) => { const bar = document.createElementNS('http:' + '//www.w3.org/2000/svg', 'rect');
      const height = Math.max(1, Math.min(24, v / 5)); bar.setAttribute('x', String(i * 5)); bar.setAttribute('y', String(24 - height));
      bar.setAttribute('width', '3'); bar.setAttribute('height', String(height)); bar.setAttribute('fill', 'currentColor'); svg.appendChild(bar); });
  }
  function healthLevel(rttMs, bufMs, lossDelta, dropDelta, freezeDelta, throttled) {
    if (lossDelta > 0 || (rttMs !== null && rttMs > 80) || dropDelta > 0 || freezeDelta > 0) return 'weak';
    if ((rttMs !== null && rttMs > 35) || bufMs > 70 || throttled) return 'fair';
    return 'good';
  }

  setInterval(async () => {
    const conn = pc;
    if (!conn || conn.connectionState !== 'connected') return;
    let report;
    try { report = await conn.getStats(); } catch (e) { return; }
    if (pc !== conn) return;
    let v = null;
    let a = null;
    let rtt = null;
    report.forEach((s) => {
      if (s.type === 'inbound-rtp' && s.kind === 'video') v = s;
      if (s.type === 'inbound-rtp' && s.kind === 'audio') a = s;
      if (s.type === 'candidate-pair' && s.nominated && s.state === 'succeeded' && s.currentRoundTripTime !== undefined) {
        rtt = s.currentRoundTripTime;
      }
    });
    if (!v) return;
    const last = lastStats && lastStats.id === v.id ? lastStats : null;
    const lastA = a && lastSound && lastSound.id === a.id ? lastSound : null;
    sendStats(v, last, a, lastA);
    lastStats = v;
    lastSound = a;
    if ($('stats').hidden) return;

    const rttMs = rtt !== null ? Math.round(rtt * 1000) : null;
    const buf = last ? Math.round(bufferMs(v, last)) : 0;
    const lossDelta = last ? Math.max(0, (v.packetsLost || 0) - (last.packetsLost || 0)) : 0;
    const dropDelta = last ? Math.max(0, (v.framesDropped || 0) - (last.framesDropped || 0)) : 0;
    const freezeDelta = last ? Math.max(0, (v.freezeCount || 0) - (last.freezeCount || 0)) : 0;
    const throttled = hostRate.max > 0 && hostRate.applied > 0 && hostRate.applied < hostRate.max;
    const health = healthLevel(rttMs, buf, lossDelta, dropDelta, freezeDelta, throttled);

    $('statsHealth').textContent = health === 'good' ? 'Good' : health === 'fair' ? 'Fair' : 'Weak';
    $('statsHealthWrap').className = 'stats-health' + (health === 'good' ? '' : ' ' + health);
    $('statsDot').className = 'dot' + (health === 'good' ? '' : ' ' + health);
    $('statsMain').textContent = (v.frameWidth || 0) + '×' + (v.frameHeight || 0) + ' · '
      + Math.round(v.framesPerSecond || 0) + ' fps · ' + videoName
      + (hostRate.applied ? ' · ' + formatMbpsShort(hostRate.applied) : '');

    const parts = [];
    if (last) {
      const secs = (v.timestamp - last.timestamp) / 1000;
      if (secs > 0) {
        const mbps = ((v.bytesReceived - last.bytesReceived) * 8 / secs / 1e6).toFixed(1) + ' Mbps';
        parts.push(throttled ? mbps + ' (auto ' + formatMbpsShort(hostRate.applied) + ')' : mbps);
      }
      const decoded = (v.framesDecoded || 0) - (last.framesDecoded || 0);
      if (decoded > 0 && v.totalDecodeTime !== undefined) {
        parts.push('Dec ' + (((v.totalDecodeTime - (last.totalDecodeTime || 0)) / decoded) * 1000).toFixed(1) + ' ms');
      }
      if (buf > 0) parts.push('Buf ' + buf + ' ms');
    }
    if (rttMs !== null || hostTelemetry.rtt) parts.push('RTT ' + (rttMs !== null ? rttMs : hostTelemetry.rtt) + ' ms');
    if (throttled && hostTelemetry.pressure) parts.push(['', 'Deck priority', 'Packet loss', 'RTT queue', 'Browser freeze'][hostTelemetry.pressure] || 'Host adjustment');
    parts.push('Freezes ' + (v.freezeCount || 0));
    if (a) parts.push('Audio loss ' + (a.packetsLost || 0) + ', buffer ' + Math.round(bufferMs(a, lastA)) + ' ms');
    drawSpark(rttMs !== null ? rttMs : hostTelemetry.rtt);
    parts.push('Loss ' + (v.packetsLost || 0) + (hostTelemetry.loss ? ' · host ' + hostTelemetry.loss + '‰' : ''));
    $('statsMetrics').textContent = parts.join(' · ');

    const pad = activePad();
    $('statsPad').textContent = pad ? 'Controller: ' + pad.id.slice(0, 40) : SETTINGS.touchMode.value === 'gamepad' ? 'Virtual controller' : 'No controller yet';
  }, 1000);

  window.addEventListener('gamepadconnected', (e) => {
    if (!streaming) setGamepadNote('Controller ready: ' + e.gamepad.id.slice(0, 48), 'ready');
    else toast('Controller connected', 2500);
  });

  // Touch pointers are independent of the browser's emulated mouse events.
  const virtualState = Object.assign({}, NEUTRAL);
  const virtualPointers = new Map();
  const virtualKeys = new Map();
  const touchPoints = new Map();
  let gesture = null;
  function resetVirtual() {
    virtualPointers.clear();
    virtualKeys.clear();
    document.querySelectorAll('#virtualPad .pressed').forEach((el) => { el.classList.remove('pressed'); });
    document.querySelectorAll('#virtualPad .stick-nub').forEach((el) => { el.style.transform = ''; });
    touchPoints.clear(); if (gesture) clearTimeout(gesture.timer); gesture = null;
    pendingDx = 0; pendingDy = 0; wheelAccum = 0;
    Object.keys(virtualState).forEach((key) => { virtualState[key] = 0; });
    if (mouseButtons) { mouseButtons = 0; if (streaming) sendMouse(0, 0, 0, null); }
    if (streaming && current && current.input) sendSnapshot(encodePad(NEUTRAL));
  }
  function updateTouchUI() {
    const mobile = document.documentElement.getAttribute('data-device') === 'mobile';
    const enabled = mobile && streaming && current && current.input && $('menu').hidden;
    $('virtualPad').hidden = !enabled || SETTINGS.touchMode.value !== 'gamepad';
    $('virtualPad').style.opacity = { low: '0.4', medium: '0.65', high: '0.85' }[SETTINGS.touchOpacity.value];
    $('oskButton').hidden = !enabled;
    $('oskInput').disabled = !enabled;
    if (!enabled) $('oskInput').blur();
  }
  function rebuildVirtual() {
    Object.keys(virtualState).forEach((key) => { virtualState[key] = 0; });
    function applyVirtual(p) {
      if (p.button === 'LT') virtualState.lt = 255;
      else if (p.button === 'RT') virtualState.rt = 255;
      else if (p.button) virtualState.buttons |= BTN[p.button] || 0;
      else if (p.stick) { virtualState[p.stick === 'left' ? 'lx' : 'rx'] = p.x; virtualState[p.stick === 'left' ? 'ly' : 'ry'] = p.y; }
    }
    virtualKeys.forEach(applyVirtual);
    virtualPointers.forEach(applyVirtual);
  }
  const overlay = $('virtualPad');
  function moveVirtual(e) {
    const p = virtualPointers.get(e.pointerId);
    if (!p || !p.stick) return;
    const r = p.element.getBoundingClientRect();
    let x = (e.clientX - r.left - r.width / 2) / (r.width / 2);
    let y = (e.clientY - r.top - r.height / 2) / (r.height / 2);
    const length = Math.sqrt(x * x + y * y); if (length > 1) { x /= length; y /= length; }
    const nub = p.element.querySelector('.stick-nub');
    if (nub) nub.style.transform = 'translate(' + (x * 20) + 'px, ' + (y * 20) + 'px)';
    p.x = Math.round(x * (x < 0 ? 32768 : 32767)); p.y = Math.round(y * (y < 0 ? 32768 : 32767));
    rebuildVirtual();
  }
  overlay.addEventListener('pointerdown', (e) => {
    const button = e.target.getAttribute('data-pad'); const stick = e.target.getAttribute('data-stick');
    if (!button && !stick) return;
    if (stick && (Array.from(virtualPointers.values()).some((p) => p.stick === stick) || virtualKeys.has(e.target))) return;
    e.preventDefault(); try { e.target.setPointerCapture(e.pointerId); } catch (_) {}
    virtualPointers.set(e.pointerId, { button: button, stick: stick, element: e.target, x: 0, y: 0 });
    if (stick) moveVirtual(e); else { e.target.classList.add('pressed'); rebuildVirtual(); }
  });
  function releaseVirtualKey(element) {
    if (!virtualKeys.has(element)) return;
    virtualKeys.delete(element);
    if (!Array.from(virtualPointers.values()).some((p) => p.element === element)) {
      element.classList.remove('pressed');
      const nub = element.querySelector('.stick-nub');
      if (nub) nub.style.transform = '';
    }
    rebuildVirtual();
  }
  overlay.addEventListener('keydown', (e) => {
    const element = e.target;
    const button = element.getAttribute('data-pad');
    const stick = element.getAttribute('data-stick');
    const key = e.key;
    if (button && (key === ' ' || key === 'Enter' || key === 'Spacebar')) {
      e.preventDefault();
      if (e.repeat || virtualKeys.has(element)) return;
      virtualKeys.set(element, { button: button, element: element });
      element.classList.add('pressed');
      rebuildVirtual();
    } else if (stick && /^Arrow(Left|Right|Up|Down)$/.test(key)) {
      e.preventDefault();
      if (e.repeat || Array.from(virtualPointers.values()).some((p) => p.stick === stick)) return;
      let state = virtualKeys.get(element);
      if (!state) { state = { stick: stick, element: element, keys: {} }; virtualKeys.set(element, state); }
      state.keys[key] = true;
      updateStickKeys(state);
    }
  });
  function updateStickKeys(state) {
    const x = (state.keys.ArrowRight ? 1 : 0) - (state.keys.ArrowLeft ? 1 : 0);
    const y = (state.keys.ArrowDown ? 1 : 0) - (state.keys.ArrowUp ? 1 : 0);
    const scale = x && y ? Math.SQRT1_2 : 1;
    state.x = Math.round(x * scale * (x < 0 ? 32768 : 32767));
    state.y = Math.round(y * scale * (y < 0 ? 32768 : 32767));
    const nub = state.element.querySelector('.stick-nub');
    if (nub) nub.style.transform = 'translate(' + (x * scale * 20) + 'px, ' + (y * scale * 20) + 'px)';
    rebuildVirtual();
  }
  overlay.addEventListener('keyup', (e) => {
    const state = virtualKeys.get(e.target);
    if (!state) return;
    if (state.button && (e.key === ' ' || e.key === 'Enter' || e.key === 'Spacebar')) {
      e.preventDefault(); releaseVirtualKey(e.target);
    } else if (state.stick && state.keys[e.key]) {
      e.preventDefault(); delete state.keys[e.key];
      if (Object.keys(state.keys).length) updateStickKeys(state);
      else releaseVirtualKey(e.target);
    }
  });
  overlay.addEventListener('focusout', (e) => { releaseVirtualKey(e.target); });
  overlay.addEventListener('click', (e) => {
    const button = e.target.getAttribute('data-pad');
    if (!button || e.detail !== 0 || virtualKeys.has(e.target)) return;
    const element = e.target;
    virtualKeys.set(element, { button: button, element: element });
    element.classList.add('pressed'); rebuildVirtual();
    setTimeout(() => { releaseVirtualKey(element); }, 100);
  });
  overlay.addEventListener('pointermove', moveVirtual);
  function endVirtual(e) {
    const p = virtualPointers.get(e.pointerId);
    if (!p) return;
    virtualPointers.delete(e.pointerId);
    if (p.stick) { const nub = p.element.querySelector('.stick-nub'); if (nub) nub.style.transform = ''; }
    else if (!virtualKeys.has(p.element) && !Array.from(virtualPointers.values()).some((other) => other.element === p.element)) p.element.classList.remove('pressed');
    rebuildVirtual();
  }
  overlay.addEventListener('pointerup', endVirtual);
  overlay.addEventListener('pointercancel', endVirtual);
  overlay.addEventListener('lostpointercapture', endVirtual);
  function touchEvent(e) { return e.pointerType === 'touch' && inputOn() && SETTINGS.touchMode.value === 'touchpad'; }
  video.addEventListener('pointerdown', (e) => {
    if (!touchEvent(e)) return;
    e.preventDefault(); e.stopImmediatePropagation(); unlockSound();
    try { video.setPointerCapture(e.pointerId); } catch (_) {}
    touchPoints.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (!gesture) {
      gesture = { start: performance.now(), moved: false, count: 1, dragging: false };
      gesture.timer = setTimeout(() => { if (gesture && gesture.count === 1 && !gesture.moved && inputOn()) { gesture.dragging = true; mouseButtons = 1; sendMouse(0, 0, 0, null); } }, 450);
    }
    gesture.count = Math.max(gesture.count, touchPoints.size);
    if (gesture.count > 1) { clearTimeout(gesture.timer); if (gesture.dragging) { mouseButtons = 0; sendMouse(0, 0, 0, null); gesture.dragging = false; } }
  }, true);
  video.addEventListener('pointermove', (e) => {
    if (!touchPoints.has(e.pointerId)) return;
    e.preventDefault(); e.stopImmediatePropagation();
    const p = touchPoints.get(e.pointerId); const dx = e.clientX - p.x; const dy = e.clientY - p.y;
    p.x = e.clientX; p.y = e.clientY;
    if (Math.abs(dx) + Math.abs(dy) > 1) gesture.moved = true;
    if (touchPoints.size > 1) wheelAccum += dy * 2;
    else { pendingDx += Math.round(dx); pendingDy += Math.round(dy); }
  }, true);
  function endTouch(e) {
    if (!touchPoints.has(e.pointerId)) return;
    e.preventDefault(); e.stopImmediatePropagation(); touchPoints.delete(e.pointerId);
    if (e.type !== 'pointerup') { resetVirtual(); return; }
    if (!touchPoints.size && gesture) {
      clearTimeout(gesture.timer);
      if (gesture.dragging) { mouseButtons = 0; sendMouse(0, 0, 0, null); }
      else if (!gesture.moved && performance.now() - gesture.start < 400) {
        mouseButtons = gesture.count > 1 ? 2 : 1; sendMouse(0, 0, 0, null); mouseButtons = 0; sendMouse(0, 0, 0, null);
      }
      gesture = null;
    }
  }
  ['pointerup', 'pointercancel', 'lostpointercapture'].forEach((name) => video.addEventListener(name, endTouch, true));
  window.addEventListener('blur', resetVirtual);
  document.addEventListener('visibilitychange', () => { if (document.hidden) resetVirtual(); });
  $('oskButton').addEventListener('click', () => $('oskInput').focus());
  function tapKey(code, shift) {
    if (!inputOn() || !code) return;
    if (shift) sendEvent(encodeKey(KEYS.ShiftLeft, true));
    sendEvent(encodeKey(code, true)); sendEvent(encodeKey(code, false));
    if (shift) sendEvent(encodeKey(KEYS.ShiftLeft, false));
  }
  $('oskInput').addEventListener('keydown', (e) => {
    e.stopPropagation();
    if (e.key === 'Backspace' || e.key === 'Enter') { e.preventDefault(); tapKey(KEYS[e.key], false); }
  }, true);
  $('oskInput').addEventListener('input', (e) => {
    const chars = e.target.value; e.target.value = '';
    const plain = '1234567890-=[]\\;\'`,./'; const shifted = '!@#$%^&*()_+{}|:"~<>?';
    const names = ['Digit1','Digit2','Digit3','Digit4','Digit5','Digit6','Digit7','Digit8','Digit9','Digit0','Minus','Equal','BracketLeft','BracketRight','Backslash','Semicolon','Quote','Backquote','Comma','Period','Slash'];
    Array.from(chars).forEach((ch) => {
      let name = ''; let shift = false;
      if (/[a-z]/i.test(ch) && ch.length === 1) { name = 'Key' + ch.toUpperCase(); shift = ch !== ch.toLowerCase(); }
      else if (ch === ' ') name = 'Space';
      else { let i = plain.indexOf(ch); if (i < 0) { i = shifted.indexOf(ch); shift = i >= 0; } if (i >= 0) name = names[i]; }
      tapKey(KEYS[name], shift);
    });
  });

  applyDevice();
  video.volume = Number(SETTINGS.volume.value) / 100;
  boot();
})();
