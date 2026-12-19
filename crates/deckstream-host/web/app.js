// DeckStream browser client. Receives the PC's picture and sound over WebRTC and sends controllers, keyboard and
// mouse back over two data channels (see src/web/protocol.rs). Written for TV browsers too: plain ES2017, and every
// control reachable with a remote's arrow keys and OK.
'use strict';

(function () {
  const $ = (id) => document.getElementById(id);
  const video = $('video');

  // ---------------------------------------------------------------------------------------------- storage & API
  const store = {
    get(key, fallback) {
      try {
        const v = localStorage.getItem('deckstream.' + key);
        return v === null ? fallback : JSON.parse(v);
      } catch (e) {
        return fallback;
      }
    },
    set(key, value) {
      try {
        localStorage.setItem('deckstream.' + key, JSON.stringify(value));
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
    const res = await fetch(path, init);
    let data = {};
    try { data = await res.json(); } catch (e) { /* empty body */ }
    if (!res.ok) {
      const err = new Error(data.error || ('The PC answered ' + res.status));
      err.status = res.status;
      throw err;
    }
    return data;
  }

  // ------------------------------------------------------------------------------------------------------ screens
  const screens = ['loading', 'pair', 'home'];
  function show(name) {
    screens.forEach((s) => { $(s).hidden = s !== name; });
    const first = name === 'pair' ? $('askCode') : name === 'home' ? $('start') : null;
    if (first) first.focus();
  }

  let toastTimer = 0;
  function toast(text, ms) {
    const el = $('toast');
    el.textContent = text;
    el.hidden = !text;
    clearTimeout(toastTimer);
    if (text && ms) toastTimer = setTimeout(() => { el.hidden = true; }, ms);
  }

  let status = { host: 'the PC', input: true, audio: true };

  async function boot() {
    if (!window.isSecureContext) {
      $('gamepadNote').textContent = 'This page is not on HTTPS, so the browser hides controllers from it.';
    }
    if (!window.RTCPeerConnection) {
      $('loading').querySelector('p').textContent = 'This browser cannot receive WebRTC streams.';
      return;
    }
    try {
      status = await api('/api/status');
    } catch (e) {
      $('loading').querySelector('p').textContent = 'The PC does not answer: ' + e.message;
      setTimeout(boot, 3000);
      return;
    }
    document.querySelectorAll('.host').forEach((el) => { el.textContent = status.host; });
    if (!status.input) {
      $('input').checked = false;
      $('input').disabled = true;
    }
    if (!status.audio) {
      $('audio').checked = false;
      $('audio').disabled = true;
    }
    show(status.paired ? 'home' : 'pair');
  }

  // ------------------------------------------------------------------------------------------------------ pairing
  $('askCode').addEventListener('click', async () => {
    $('pairError').textContent = '';
    try {
      await api('/api/pair/request', {});
      $('pairError').textContent = '';
      toast('The code is on the PC now.', 4000);
      $('code').focus();
    } catch (e) {
      $('pairError').textContent = e.message;
    }
  });

  function deviceName() {
    const ua = navigator.userAgent;
    const known = [['Web0S', 'LG TV'], ['Tizen', 'Samsung TV'], ['SMART-TV', 'Smart TV'], ['Android TV', 'Android TV'],
      ['BRAVIA', 'Sony TV'], ['CrKey', 'Chromecast'], ['AFT', 'Fire TV'], ['Android', 'Android'], ['iPhone', 'iPhone'],
      ['iPad', 'iPad'], ['Macintosh', 'Mac'], ['Windows', 'Windows'], ['Linux', 'Linux']];
    for (let i = 0; i < known.length; i++) if (ua.indexOf(known[i][0]) >= 0) return known[i][1] + ' browser';
    return 'browser';
  }

  async function pair() {
    const code = $('code').value.replace(/\D/g, '');
    if (code.length !== 6) {
      $('pairError').textContent = 'The code has six digits.';
      return;
    }
    try {
      const res = await api('/api/pair', { code: code, name: deviceName() });
      store.set('token', res.token);
      $('code').value = '';
      show('home');
    } catch (e) {
      $('pairError').textContent = e.message;
    }
  }
  $('pairButton').addEventListener('click', pair);
  $('code').addEventListener('keydown', (e) => { if (e.key === 'Enter') pair(); });

  // ----------------------------------------------------------------------------------------------------- settings
  const settingIds = ['resolution', 'fps', 'kbps', 'audio', 'input'];
  settingIds.forEach((id) => {
    const el = $(id);
    const saved = store.get('setting.' + id, null);
    if (saved !== null) {
      if (el.type === 'checkbox') el.checked = !!saved; else el.value = saved;
    }
    el.addEventListener('change', () => store.set('setting.' + id, el.type === 'checkbox' ? el.checked : el.value));
  });

  function wantedSettings() {
    const size = $('resolution').value.split('x').map(Number);
    return {
      width: size[0], height: size[1], fps: Number($('fps').value), kbps: Number($('kbps').value),
      audio: $('audio').checked, input: $('input').checked,
    };
  }

  // ------------------------------------------------------------------------------------------------------ session
  let pc = null;
  let sessionId = null;
  let streaming = false; // the user wants a stream (reconnects keep it so)
  let channels = { input: null, pad: null };
  let current = null; // settings of the running stream
  let reconnectTimer = 0;
  let disconnectTimer = 0;
  let wakeLock = null;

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
    const video = { contentType: 'video/AV1', width: s.width, height: s.height, bitrate: s.kbps * 1000, framerate: s.fps };
    try {
      const info = await navigator.mediaCapabilities.decodingInfo({ type: 'webrtc', video: video });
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
    lastStats = null;
    lastSound = null;
    video.srcObject = null;
  }

  async function startStream() {
    clearTimeout(reconnectTimer);
    streaming = true;
    current = wantedSettings();
    $('homeError').textContent = '';
    hideScreensForStream();
    toast('Connecting…');
    try {
      if (document.documentElement.requestFullscreen && !document.fullscreenElement) {
        document.documentElement.requestFullscreen().catch(() => {});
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
        $('pairError').textContent = 'The PC no longer knows this screen. Pair again.';
        return;
      }
      if (isPermanent(e)) {
        // Trying again would fail the same way and start (and stop) a capture on the PC each time.
        stopStream();
        $('homeError').textContent = 'The stream could not start: ' + e.message;
        return;
      }
      retry('Could not connect: ' + e.message);
    }
  }

  // Errors that do not go away by waiting: the browser refused the PC's offer, or the PC refused the request.
  // Network failures (TypeError from fetch), a stream that ended meanwhile (409) and the PC failing to start a
  // capture (500, say while the monitor wakes up) are worth another try.
  function isPermanent(e) {
    if (typeof DOMException !== 'undefined' && e instanceof DOMException) return true;
    return e.status === 400 || e.status === 403 || e.status === 404;
  }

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
      video.muted = !current.audio;
      video.play().catch(() => {
        // Sound may need a gesture first; the picture never does.
        video.muted = true;
        video.play().catch(() => {});
        if (current.audio) toast('Press OK or click for sound.', 5000);
      });
    };
    conn.ondatachannel = (e) => {
      const ch = e.channel;
      ch.binaryType = 'arraybuffer';
      if (ch.label === 'input') {
        channels.input = ch;
        ch.onmessage = (m) => onHostMessage(m.data);
        // The PC ended the stream (it was replaced, or the PC is shutting down).
        ch.onclose = () => { if (pc === conn) retry('The PC ended the stream. Reconnecting…'); };
      } else if (ch.label === 'pad') {
        channels.pad = ch;
      }
    };
    conn.onconnectionstatechange = () => {
      if (pc !== conn) return;
      if (conn.connectionState === 'connected') {
        retryMs = FIRST_RETRY_MS;
        toast('', 0);
        showMenuButton();
        clearTimeout(disconnectTimer);
      } else if (conn.connectionState === 'failed' || conn.connectionState === 'closed') {
        retry('The connection to the PC broke. Reconnecting…');
      } else if (conn.connectionState === 'disconnected') {
        // Browsers wait up to half a minute before calling this "failed"; the PC is either back within seconds or gone.
        clearTimeout(disconnectTimer);
        disconnectTimer = setTimeout(() => {
          if (pc === conn && conn.connectionState === 'disconnected') retry('The PC stopped answering. Reconnecting…');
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
    toast(message + (wait > 2500 ? ' (again in ' + Math.round(wait / 1000) + ' s)' : ''));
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
    if (document.fullscreenElement && document.exitFullscreen) document.exitFullscreen().catch(() => {});
    $('menu').hidden = true;
    $('menuButton').hidden = true;
    $('stats').hidden = true;
    toast('', 0);
    show('home');
  }

  function hideScreensForStream() {
    screens.forEach((s) => { $(s).hidden = true; });
    $('stats').hidden = !store.get('stats', false);
    video.focus();
  }

  $('start').addEventListener('click', startStream);
  window.addEventListener('pagehide', () => {
    if (sessionId !== null) api('/api/session/stop', { id: sessionId }, { keepalive: true }).catch(() => {});
  });

  // ---------------------------------------------------------------------------------------------- host messages
  function onHostMessage(data) {
    if (!(data instanceof ArrayBuffer) || data.byteLength < 7) return;
    const v = new DataView(data);
    if (v.getUint8(0) === 1) rumble(v.getUint16(1, true), v.getUint16(3, true), v.getUint16(5, true));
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

  function sendAlive() {
    const ch = channels.pad;
    if (ch && ch.readyState === 'open' && ch.bufferedAmount < 65536) ch.send(new Uint8Array([0]));
  }

  function inputOn() {
    return streaming && current && current.input && $('menu').hidden;
  }

  // ------------------------------------------------------------------------------------------------- gamepads
  const BTN = { A: 1, B: 2, X: 4, Y: 8, LB: 16, RB: 32, BACK: 64, START: 128, GUIDE: 256, LS: 512, RS: 1024,
    UP: 2048, DOWN: 4096, LEFT: 8192, RIGHT: 16384 };
  // Standard Gamepad API layout, button index -> DeckStream bit. 6 and 7 are the analog triggers.
  const BUTTON_BITS = [BTN.A, BTN.B, BTN.X, BTN.Y, BTN.LB, BTN.RB, 0, 0, BTN.BACK, BTN.START, BTN.LS, BTN.RS,
    BTN.UP, BTN.DOWN, BTN.LEFT, BTN.RIGHT, BTN.GUIDE];

  let activeIndex = null;
  const lastPadKey = {};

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
    if (!state) return;

    // Hold LB + RB + View for a moment: the menu, on any screen.
    const combo = BTN.LB | BTN.RB | BTN.BACK;
    if ((state.buttons & combo) === combo) {
      if (!comboSince) comboSince = now;
      if (now - comboSince > 600 && comboSince !== -1) {
        comboSince = -1;
        if (streaming) toggleMenu();
      }
    } else {
      comboSince = 0;
    }

    if (!$('menu').hidden || !streaming) {
      menuWithPad(state, now);
      state = NEUTRAL;
    }
    if (!(current && current.input)) return;
    const key = padKey(state) + '|' + state.lx + ',' + state.ly + ',' + state.rx + ',' + state.ry;
    if (key !== lastSentPad || now - lastPadSentAt > 100) {
      sendSnapshot(encodePad(state));
      lastSentPad = key;
      lastPadSentAt = now;
    }
  }

  // Menus and the start screen with a controller: D-pad or stick moves, A presses, B closes.
  function menuWithPad(s, now) {
    let dir = 0;
    if (s.buttons & BTN.UP || s.ly < -20000 || s.buttons & BTN.LEFT || s.lx < -20000) dir = -1;
    if (s.buttons & BTN.DOWN || s.ly > 20000 || s.buttons & BTN.RIGHT || s.lx > 20000) dir = 1;
    const pressed = s.buttons & ~menuPadPrev;
    menuPadPrev = s.buttons;
    if (dir && now >= menuRepeatAt) {
      moveFocus(dir);
      menuRepeatAt = now + 220;
    } else if (!dir) {
      menuRepeatAt = 0;
    }
    if (pressed & BTN.A && document.activeElement && document.activeElement.click) document.activeElement.click();
    if (pressed & BTN.B && streaming && !$('menu').hidden) toggleMenu();
  }

  function moveFocus(dir) {
    const scope = !$('menu').hidden ? $('menu') : document.querySelector('.screen:not([hidden])');
    if (!scope) return;
    const items = Array.prototype.filter.call(scope.querySelectorAll('button, select, input'),
      (el) => !el.disabled && el.offsetParent !== null);
    if (!items.length) return;
    const at = items.indexOf(document.activeElement);
    items[(at + dir + items.length) % items.length].focus();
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
  // A TV remote's Back key: never sent to the PC, it opens the menu.
  function isRemoteBack(e) {
    return e.key === 'GoBack' || e.key === 'BrowserBack' || e.keyCode === 461 || e.keyCode === 10009;
  }

  const heldKeys = new Set();

  function encodeKey(code, pressed) {
    return new Uint8Array([3, code & 255, code >> 8, pressed ? 1 : 0]);
  }

  document.addEventListener('keydown', (e) => {
    if (!streaming) return;
    if (isRemoteBack(e) || (e.ctrlKey && e.shiftKey && e.code === 'KeyM')) {
      e.preventDefault();
      if (!e.repeat) toggleMenu();
      return;
    }
    if (!inputOn()) return;
    const code = KEYS[e.code];
    if (!code) return;
    e.preventDefault();
    if (e.repeat || heldKeys.has(code)) return;
    heldKeys.add(code);
    sendEvent(encodeKey(code, true));
  });

  document.addEventListener('keyup', (e) => {
    const code = KEYS[e.code];
    if (!code || !heldKeys.has(code)) return;
    e.preventDefault();
    heldKeys.delete(code);
    sendEvent(encodeKey(code, false));
  });

  function releaseEverything() {
    heldKeys.forEach((code) => sendEvent(encodeKey(code, false)));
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

  // Where in the picture a point on the page is, 0..65535 each way, or null outside it (the letterbox bars).
  function pictureAt(clientX, clientY) {
    const vw = video.videoWidth;
    const vh = video.videoHeight;
    if (!vw || !vh) return null;
    const r = video.getBoundingClientRect();
    const scale = Math.min(r.width / vw, r.height / vh);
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
    if (!inputOn()) return;
    if (locked()) {
      pendingDx += e.movementX || 0;
      pendingDy += e.movementY || 0;
    } else {
      const at = pictureAt(e.clientX, e.clientY);
      if (at) pendingAt = at;
    }
  });

  function onButton(e, down) {
    if (!inputOn()) return;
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
  video.addEventListener('pointerdown', (e) => {
    if (video.muted && current && current.audio) video.muted = false;
    // The release has to reach us even when the pointer has left the picture by then.
    try { video.setPointerCapture(e.pointerId); } catch (err) { /* pointer gone already */ }
    onButton(e, true);
  });
  video.addEventListener('pointerup', (e) => onButton(e, false));
  video.addEventListener('contextmenu', (e) => e.preventDefault());
  video.addEventListener('wheel', (e) => {
    if (!inputOn()) return;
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
      // What is held, again and again: a lost release cannot leave a key down on the PC.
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
  // Timers rather than animation frames: those stop while the page is hidden and run at the display's pace.
  setInterval(tick, 4);

  // -------------------------------------------------------------------------------------------------------- menu
  function toggleMenu() {
    const menu = $('menu');
    if (menu.hidden) {
      releaseEverything();
      if (document.pointerLockElement && document.exitPointerLock) document.exitPointerLock();
      menu.hidden = false;
      $('toggleStats').textContent = store.get('stats', false) ? 'Hide statistics' : 'Show statistics';
      $('lockMouse').hidden = !(current && current.input) || !video.requestPointerLock;
      $('resume').focus();
    } else {
      menu.hidden = true;
      video.focus();
    }
  }
  $('resume').addEventListener('click', toggleMenu);
  $('menuButton').addEventListener('click', toggleMenu);
  $('stop').addEventListener('click', stopStream);
  $('fullscreen').addEventListener('click', () => {
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    else if (document.documentElement.requestFullscreen) document.documentElement.requestFullscreen().catch(() => {});
  });
  $('lockMouse').addEventListener('click', () => {
    toggleMenu();
    try {
      const p = video.requestPointerLock({ unadjustedMovement: true });
      if (p && p.catch) p.catch(() => video.requestPointerLock());
    } catch (e) {
      video.requestPointerLock();
    }
    toast('Esc gives the mouse back.', 3000);
  });
  $('toggleStats').addEventListener('click', () => {
    const on = !store.get('stats', false);
    store.set('stats', on);
    $('stats').hidden = !on;
    $('toggleStats').textContent = on ? 'Hide statistics' : 'Show statistics';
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

  // --------------------------------------------------------------------------------------------------- stats
  let lastStats = null;
  let lastSound = null;
  let videoName = '';

  // [3, fps u16, decoded, dropped, freezes, freeze ms, decode ms (u32 each), buffer ms u16, lost u32], little-endian:
  // the PC writes it into its quality line, beside what it sent, so a weak link tells from a slow screen.
  // The jitter buffer's wait over the last second, in ms; its totals would average the whole stream.
  function bufferMs(s, last) {
    const emitted = (s.jitterBufferEmittedCount || 0) - (last ? last.jitterBufferEmittedCount || 0 : 0);
    return emitted > 0 ? ((s.jitterBufferDelay || 0) - (last ? last.jitterBufferDelay || 0 : 0)) / emitted * 1000 : 0;
  }

  // The picture's counters, then (when there is sound) the sound's: see BrowserStats in the host's protocol.rs.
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
    const lines = [];
    lines.push((v.frameWidth || 0) + 'x' + (v.frameHeight || 0) + ' ' + Math.round(v.framesPerSecond || 0) + ' fps ' + videoName);
    if (last) {
      const secs = (v.timestamp - last.timestamp) / 1000;
      if (secs > 0) lines.push(((v.bytesReceived - last.bytesReceived) * 8 / secs / 1e6).toFixed(1) + ' Mbps');
      const decoded = (v.framesDecoded || 0) - (last.framesDecoded || 0);
      if (decoded > 0 && v.totalDecodeTime !== undefined) {
        lines.push('decode ' + (((v.totalDecodeTime - (last.totalDecodeTime || 0)) / decoded) * 1000).toFixed(1) + ' ms');
      }
      const emitted = (v.jitterBufferEmittedCount || 0) - (last.jitterBufferEmittedCount || 0);
      if (emitted > 0) {
        lines.push('buffer ' + Math.round((v.jitterBufferDelay - last.jitterBufferDelay) / emitted * 1000) + ' ms');
      }
    }
    if (rtt !== null) lines.push('round trip ' + Math.round(rtt * 1000) + ' ms');
    lines.push('lost ' + (v.packetsLost || 0) + ' packets, dropped ' + (v.framesDropped || 0) + ' frames');
    const pad = activePad();
    lines.push(pad ? 'controller: ' + pad.id.slice(0, 40) : 'no controller seen yet (press a button)');
    $('stats').textContent = lines.join('\n');
  }, 1000);

  window.addEventListener('gamepadconnected', (e) => {
    if (!streaming) $('gamepadNote').textContent = 'Controller ready: ' + e.gamepad.id.slice(0, 48);
    else toast('Controller connected', 2500);
  });

  boot();
})();
