<p align="center">
  <img src="assets/streamdeck.svg" alt="StreamDeck logo" width="76" height="76">
</p>

<h1 align="center">StreamDeck</h1>

<p align="center">
  Ultra-low-latency, Wi-Fi-resilient game streaming for <strong>Linux (VA-API) → Steam Deck OLED</strong>, desktop PCs, and smart TV browsers.
</p>

<p align="center">
  <a href="https://gleebly.github.io/StreamDeck/">Website</a> ·
  <a href="https://github.com/gleebly/StreamDeck/releases/latest">Releases</a> ·
  <a href="https://github.com/gleebly/StreamDeck/blob/main/LICENSE">MIT License</a>
</p>

---

StreamDeck is an open-source, self-hosted game streaming suite written in Rust (Edition 2024). It includes a hardware-accelerated Linux streaming host, a Steam Deck OLED & desktop client with a built-in Steam game launcher, a GTK/WebKit desktop companion app, and a couch-friendly WebRTC browser/TV client. No accounts, no cloud relays, and no subscriptions — traffic travels directly between your devices over LAN, direct IPv6/IPv4, Tailscale, or ZeroTier.

## Why StreamDeck vs. Fixed-Bitrate Streamers

| Common streaming bottleneck | How StreamDeck handles it |
| :--- | :--- |
| **Fixed bitrate** causes bufferbloat and multi-second freezes when Wi-Fi slows down | **Queue-based ABR (`AbrController`)** slows down only for a *standing* queue rather than random packet loss, and retargets the VA-API encoder live without emitting a keyframe (`va_live`). |
| **Bursty UDP frames** overflow Wi-Fi airtime buffers | **`FramePacer`** sends each frame in small batches at about 200 Mbps on Wi-Fi instead of all at once, so small frames arrive within 1–2 ms. |
| **Dropped packets freeze the image** until a full keyframe arrives | **Per-frame Reed-Solomon FEC** paired with immediate loss-driven NACK resends (`recovery.rs`). Encoded frames are never dropped on the host; a silent link pauses the encoder instead to keep the reference chain intact. |
| **Wi-Fi gaps** deliver many frames at once, and dropping them breaks the picture | The client decodes the whole burst at full speed and shows the newest picture. Only a decoder that is still behind after 120 ms, or 48 frames behind, drops some and asks for a keyframe. |
| **Input lag spikes** whenever video queues up | **Dedicated `ChaCha20-Poly1305` AEAD-encrypted input channel** with button-change duplication, injected directly into kernel `/dev/uinput` (Xbox 360 gamepad with rumble, mouse, and filtered keyboard). |
| **Manual home vs. remote switching** and relay overhead | **Happy-Eyeballs endpoint racing** probes LAN IP, direct public IPv6/IPv4, Tailscale, and ZeroTier simultaneously on connect and after Steam Deck sleep/wake, automatically picking the fastest direct UDP path. |
| **Resolution / monitor power mismatch** | Zero-popup KWin DMABuf monitor capture (with Portal or virtual display fallback) streams at the monitor's aspect ratio while the client scales and letterboxes. Switching off all physical monitors automatically spawns a virtual display while streaming. |

## Key Features

- **Adaptive Wi-Fi transport:** Queue-aware congestion control, shard pacing, per-frame Reed-Solomon FEC, fast NACK recovery, DSCP `AF41` Wi-Fi video-class marking, and automatic endpoint racing across home and remote networks.
- **Hardware-first video & audio:** 10-bit HEVC Main10 (`P010_10LE`), HEVC, AV1, and H.264 VA-API encoding with zero-copy DMABuf-to-OpenGL Lanczos decoding on Linux/SteamOS (`gl_video.rs`), plus low-delay 10 ms Opus audio with previous-packet redundancy for the native client.
- **Desktop Companion App (`streamdeck-desktop`):** Manage the host service (`Start`, `Stop`, `Restart`, `Start on login`), view live 6-digit pairing PINs, rename or immediately revoke devices, configure host settings without editing files, copy Quick Connect links/QR codes, run system diagnostics, and view sanitized host logs.
- **Steam Deck OLED launcher & UI (`streamdeck-client`):** Controller-first dark-glass OLED UI with embedded pure-Rust Noto Sans typography, Steam + non-Steam library grid with cover art (`All` / `Recent` / `Running` filters), slide-over settings & PC controls drawer, LAN auto-discovery, on-screen address/PIN keypads, and saved per-PC profiles.
- **Smart TV, phone & browser streaming:** Built-in HTTPS WebRTC server (`https://<host-ip>:47990`) designed for TV remotes from the couch, supporting H.264 or optional hardware AV1, browser Gamepad API controllers, keyboard/mouse capture, or using your Steam Deck as the controller while the TV displays the game.
- **Automatic monitors-off streaming:** Power down physical desktop monitors while playing; the host spawns a KWin virtual display (`1280×800` by default) only while streaming and switches back automatically when a physical monitor returns.
- **Security by design:** Ephemeral X25519 + BLAKE3 + `ChaCha20-Poly1305` 6-digit PIN pairing, per-device 256-bit keys stored with mode `0600`, instant device revocation, filtered dangerous keyboard keys (power/radio/`Alt+SysRq`), strict CSP with no open TCP port in the desktop app, and a user-only Unix control socket.

---

## Requirements

### Toolchain
- **Rust & Cargo** (Edition 2024; workspace version `0.1.0`).

### Linux Host (`streamdeck-host`)
Primary target, built and tested on KDE Plasma 6 (Wayland) with AMD Mesa VA-API graphics:
- **GStreamer 1.x** (`gstreamer-1.0`, `gstreamer-app-1.0`, `gstreamer-video-1.0`, `gstreamer-audio-1.0`, `gstreamer-sdp-1.0`, `gstreamer-webrtc-1.0 >= 1.22`, `gstreamer-allocators-1.0`)
- **`gst-plugins-bad`** providing VA-API elements (`vah265enc`, `vah264enc`, `vaav1enc`, `vapostproc`)
- **Optional — Browser/TV AV1:** `rtpav1pay` (`gst-plugin-rsrtp`; e.g. `sudo pacman -S gst-plugin-rsrtp` on Arch/CachyOS)
- **System libraries & tools:** Mesa VA-API (`libva.so.2`), Wayland client (`wayland-client`), PipeWire + PulseAudio compatibility (`pactl` for desktop audio capture), `/dev/uinput` write access for virtual controller/mouse/keyboard, `systemd --user` (for login autostart), optional `kscreen-doctor` (for assigning the virtual display as primary when monitors are off), and `iw` (optional Wi-Fi link telemetry).

### Desktop Companion App (`streamdeck-desktop`, Linux)
- **GTK 3** (`gtk+-3.0`)
- **WebKitGTK** (`webkit2gtk-4.1`)
- Optional: `update-desktop-database` and `gtk-update-icon-cache` for refreshing menu/icon caches.

### Native Client (`streamdeck-client`)
- **SDL2** (`sdl2`)
- **GStreamer** VA-API decoder plugins (`vah265dec`, `vah264dec`, `vaav1dec`, `vapostproc`)
- **Opus runtime library** (`libopus.so.0`, loaded dynamically at runtime)
- **OpenGL** (used for zero-copy DMABuf/shader video output, with automatic fallback to SDL textures)

### Steam Deck Deployment
- SSH enabled on the Steam Deck (`deck@<your-deck-ip>`) for the deployment script below. Subsequent paired LAN OTA updates do not need SSH.
- `scripts/deploy-to-steamdeck.sh` bundles the required GStreamer VA-API shared libraries and plugins from your build host while excluding `liborc` and `libopus` so SteamOS uses its native Zen 2 copies.

### Windows (Experimental / Portable)
Native MSVC (`scripts/build-windows.ps1`) and cross-compile (`scripts/build-windows-bundle.sh` via `cargo-xwin`) scripts exist for building portable `streamdeck-client.exe` and `streamdeck-host.exe` bundles (DXGI Desktop Duplication, AMF/NVENC/QSV/Media Foundation, WASAPI2 loopback, optional ViGEmBus + `ViGEmClient.dll` for virtual Xbox 360 controllers). `streamdeck-desktop` and the built-in browser/TV WebRTC server are Linux-only.

> Distro-specific package-manager install commands outside Arch/CachyOS (`gst-plugin-rsrtp`) are omitted because exact package names vary across distributions; install the development packages corresponding to the library names listed above.

---

## Installation & Setup

### Option A — Full Setup (Desktop App + Steam Deck Pair-on-Deck, Recommended)

```bash
git clone https://github.com/gleebly/StreamDeck.git
cd StreamDeck
./scripts/install-desktop-app.sh
./scripts/deploy-to-steamdeck.sh deck@<your-deck-ip> --pair-on-deck
./scripts/host-autostart.sh
```

What each step does:
1. **`./scripts/install-desktop-app.sh`** builds `streamdeck-desktop` in release mode, installs it to `~/.local/bin/streamdeck-desktop`, installs the SVG icon, and adds a **StreamDeck** entry to your application menu (`--no-build` skips compilation; `--uninstall` removes it cleanly).
2. **`./scripts/deploy-to-steamdeck.sh deck@<your-deck-ip> --pair-on-deck`** builds matching `streamdeck-client` and `streamdeck-host` binaries, stages an isolated SteamOS bundle under `~/Applications/streamdeck` (defaults to 1920×1080 @ 90 Hz HEVC 10-bit; pass `--native` for 1280×800 or `--codec hevc10|hevc|av1|h264`, default `hevc10`), installs the matching host binary at `~/.local/lib/streamdeck/streamdeck-host`, and restarts `streamdeck-host.service` if idle. In `--pair-on-deck` mode, no shared PSK or static IP is copied.
3. **`./scripts/host-autostart.sh`** installs, enables, and starts the `systemd --user` unit `streamdeck-host.service` (`--undo` disables and removes it). The service runs `~/.local/lib/streamdeck/streamdeck-host` rather than `target/release` so local rebuilds do not break protocol compatibility with your Deck.

**First launch on Steam Deck:**
1. In Desktop Mode, add `~/Applications/streamdeck/launch-streamdeck.sh` as a **Non-Steam Game** in Steam.
2. Launch **StreamDeck** from Gaming Mode.
3. Pick your PC from **Available PCs on Your Network** (or use **Enter Address** for manual, Tailscale, or ZeroTier IPs).
4. Enter the **6-digit PIN** shown in the **StreamDeck Desktop App** (or desktop notification). Credentials are saved securely in `~/.config/streamdeck/hosts.json`.

### Option B — Host & Desktop App Only (TV / Browser or Manual CLI)

```bash
git clone https://github.com/gleebly/StreamDeck.git
cd StreamDeck
cargo build --release
./scripts/install-desktop-app.sh --no-build
./scripts/host-autostart.sh
```

Run the host manually in a terminal instead of as a login service (only one host instance can run at a time; CLI flags override `~/.config/streamdeck/host.conf` for that run):

```bash
# Default: zero-popup KWin main monitor capture (falls back to Portal)
./target/release/streamdeck-host

# Capture a specific Wayland monitor
./target/release/streamdeck-host --monitor DP-2

# Force a dedicated KDE Virtual Display via xdg-desktop-portal
./target/release/streamdeck-host --source virtual

# Built-in test pattern (no compositor dialog)
./target/release/streamdeck-host --source test

# Move or disable the browser/TV server for this run
./target/release/streamdeck-host --web-port 48000
./target/release/streamdeck-host --no-web
```

For pre-paired SSH deployment (generates/uses `~/.config/streamdeck/psk` and auto-detects LAN, global IPv6, Tailscale, and ZeroTier endpoints):

```bash
ssh-copy-id deck@<your-deck-ip>   # optional, avoids SSH password prompts
./scripts/deploy-to-steamdeck.sh deck@<your-deck-ip>
```

To install the systemd user service and print Tailscale, ZeroTier, global IPv6, and UFW readiness checks:

```bash
./scripts/setup-remote-host.sh
```

### Firewall Ports

Open these ports on your host firewall (and forward UDP `47998` or use direct IPv6, Tailscale, or ZeroTier for off-network streaming):

| Port | Purpose |
| :--- | :--- |
| `47998/udp` | Native Steam Deck / PC client (discovery, pairing, video, audio, encrypted input) |
| `47990/tcp` | Browser / TV HTTPS UI & signaling (plain HTTP redirects to HTTPS) |
| `47991-47995/udp` | Browser / TV WebRTC media |

**UFW:**
```bash
sudo ufw allow 47998/udp && sudo ufw allow 47990/tcp && sudo ufw allow 47991:47995/udp
```

**firewalld:**
```bash
sudo firewall-cmd --permanent --add-port=47998/udp --add-port=47990/tcp --add-port=47991-47995/udp && sudo firewall-cmd --reload
```

---

## Usage

### Desktop Companion App (`streamdeck-desktop`)

Launch **StreamDeck** from your application menu (or run `streamdeck-desktop`):

- **Overview:** View host status, name, uptime, display, version, active streams, and **Quick Connect** addresses + QR code for phones/TVs. Start, stop, or restart the host and toggle **Start on login**.
- **Devices & Sync:** Click **Sync new device** for Steam Deck or TV/browser instructions, view incoming **6-digit pairing PINs** live, rename paired devices, or revoke access (immediately disconnecting any active stream).
- **Settings:** Configure friendly host name, LAN auto-discovery, preferred monitor, monitors-off streaming toggle and virtual display resolution, preferred codec, min/max bitrate, browser/TV streaming toggle & port, audio, and remote input.
- **Diagnostics:** Run checks for host service, GPU VA-API encoders, network interface, Tailscale, ZeroTier, firewall ports, and Steam library, and inspect a sanitized tail of `host.log`.
- The responsive interface supports windows down to `420×520`, including laptop, tiling-window-manager, and Steam Deck Desktop Mode layouts. Quick Connect offers device-specific tabs and Deck, PC, phone, tablet, and TV icons. It also shows live WebRTC telemetry and client version status; settings include one-click host quality presets and a 4K virtual display, and diagnostics include a live log filter.

For headless backend diagnostics (no window, pairing codes and secrets omitted):
```bash
streamdeck-desktop --check-backend
```

### Steam Deck / Native Client Controls

#### Game Launcher

| Action | Controller | Keyboard |
| :--- | :--- | :--- |
| Browse library | D-Pad / Left Stick | Arrow keys / `WASD` (`PageUp`/`PageDown`, `Home`/`End`) |
| Launch game / Desktop | `A` | `Enter` / `Space` / Click |
| Cycle quality preset, not saved (including `1440p·90/120` and `4K·60`) | `Y` | `Y` |
| Cycle video codec on the launcher grid, not saved | — | `C` |
| Filter library (`All` / `Recent` / `Running`) | `LB` / `RB` | `Tab` / `Shift+Tab` / `1`–`3` |
| Refresh Steam library | `X` | `R` / `F5` |
| Open / close **Settings & PC Controls** drawer | `Menu` | `M` / `F2` |
| Switch or pair desktop PC | `View` | `P` |
| Quit launcher (or close drawer) | `B` | `Esc` |

Inside the **Settings & PC Controls** drawer you can adjust **Quality Preset**, **Video Codec**, **Max Bitrate** (`10`–`120 Mbps`), **Frame Pacing**, **Performance HUD**, toggle **PC Browser / TV Client**, toggle **PC Monitors-Off Streaming**, **Switch or Pair Desktop PC**, or **Refresh Library**.

A quality or codec picked in the drawer is remembered for that PC. On the launcher grid, the `Y` (quality) and `C` (codec) shortcuts are not saved: they last until you quit or switch PC, so a stray press cannot lower the picture for good. The line under the selected game's name shows the quality it will stream at.

The launcher has inline library search and a fullscreen button. Its resolution-independent UI supports `Auto`, `Handheld`, `Desktop`, and `TV` scaling, with a TV overscan safe margin. **Image Sharpness** (`Off`, `Subtle`, `Crisp`) adjusts the separable OpenGL Lanczos scaler kernel without an extra rendering pass; `Off` uses the ordinary kernel. The anti-aliased dark-glass OLED telemetry HUD includes labeled health badges.

#### While Streaming

| Action | Controller | Keyboard |
| :--- | :--- | :--- |
| Cycle live telemetry HUD (`Compact` → `Detailed` → `Off`) | `LB + RB + View` | `F3` |
| Toggle fullscreen | — | `F11` / `Ctrl + Shift + F` |
| Mute / unmute audio | `LB + RB + L3` | `Ctrl + Shift + A` |
| Adjust live max bitrate (`5 / 10 / 15 / 25 / 40 / 65 / 85 / 100 / 120 Mbps`) | `LB + RB + D-Pad Up / Down` | `Ctrl + Shift + Up / Down` |
| Cycle frame pacing (`Adaptive Smooth` → `Ultra Low-Lag` → `VSync`) | `LB + RB + B` | `Ctrl + Shift + P` |
| Force clean keyframe refresh | `LB + RB + Y` | `Ctrl + Shift + K` |
| Toggle mouse absolute / relative mode (FPS cameras) | `LB + RB + R3` | `Ctrl + Shift + M` |
| Toggle shortcuts overlay | `LB + RB + Menu` | `F1` |
| Return to game launcher | Hold `LB + RB + A` | `Ctrl + Shift + L` |
| Reconnect / re-race fastest endpoint | Hold `LB + RB + X` | `Ctrl + Shift + R` |
| Quit stream cleanly | Hold `LB + RB + Menu + View` | `Ctrl + Shift + Q` |

- **Touchscreen & trackpads:** On Linux hosts, absolute pointer coordinates map accurately onto the streamed monitor (tapping clicks, dragging drags).
- **Persistence:** HUD mode, frame pacing, and max bitrate cap are saved in `~/.config/streamdeck/client.conf`.
- **One client per device:** A second copy of the client on the same device says so and closes, instead of taking the stream from the first every few seconds.
- **Input safety:** Held state is refreshed 10 times per second, and the host automatically releases all buttons and keys after 0.7 s of silence so inputs cannot stick on Wi-Fi drops. Power, sleep, suspend, wake, radio toggles, and `Alt+SysRq` combinations are blocked on the virtual keyboard.

### Smart TV, Phone & Browser Streaming

Open the QR code or `https://<host-ip>:47990` shown in the desktop app from any modern browser on your LAN, link-local network, Tailscale, or ZeroTier.

- **Self-signed HTTPS:** The host generates `~/.config/streamdeck/web-cert.pem` so browsers expose the Gamepad API (which requires a secure origin). Plain `http://` on the same port redirects to `https://`. Accept the certificate prompt once, or trust `web-cert.pem` on the device.
- **6-digit PIN pairing:** Select a label under **This device** (e.g. for a living room TV) and choose **Show a code on the PC**. The PIN appears in the desktop app, as a PC desktop notification, and in `$XDG_RUNTIME_DIR/streamdeck-web-code` (never logged). Codes are bound to the requesting IP address, expire after 5 minutes, allow 5 tries, and are rate-limited to 5 wrong tries/hour per address and 50/hour total.
- **Three controller options:**
  1. **Steam Deck as controller + TV as second screen:** Keep your Deck stream running and turn off *Controls on this screen* on the TV (mute one device).
  2. **Gamepad connected to the TV/browser device:** Works via the browser Gamepad API and appears on the PC as an Xbox 360 controller (with rumble where supported).
  3. **Keyboard & mouse:** Enable *Keyboard and mouse* (off by default on TVs, on elsewhere). Use *Capture the mouse* in the menu for camera-look games (`Esc` releases).
- **TV remote navigation:** Every screen is sized in viewport units with overscan padding and a high-contrast yellow focus ring. Arrows move/adjust, `OK` activates, and `Back` (or `OK` while keyboard input is off) opens the in-stream menu (`LB + RB + View` or `Ctrl + Shift + M` also opens it).
- **Layouts and touch:** Choose `Auto`, `Desktop`, `Mobile`, or `TV`. Mobile uses a safe-area-aware bottom-sheet menu and offers Touchpad mode (one-finger movement/tap; two-finger right-click/scroll), a multitouch virtual gamepad with opacity control, and an on-screen keyboard toggle. PC and mobile can enter the pairing code directly; TVs retain the remote-friendly keypad.
- **Playback and telemetry:** Mobile, 1440p, and 4K quality presets sit alongside local volume and Stretch screen fit controls. The compact or detailed HUD shows telemetry and the host's current adaptive-bitrate reason; detailed mode includes a round-trip-time sparkline.
- **Video, audio & adaptation:** Uses its own KWin capture and WebRTC stream alongside a Deck session. Encodes a browser-supported H.264 profile or optional hardware AV1. Standing RTT queues and browser freeze bursts trigger adaptive backoff down to a 1 Mbps floor on weak links; encoder VBV/CPB sizing scales with bitrate and frame rate (`300–3500 kb`). Audio uses 160 kbps, 10 ms stereo Opus; browser audio RED is currently disabled. Native ABR also reports link quality grades and bottleneck classification and recovers faster after transient clean-link dips.

### Updates and LAN OTA

The host and native client check upstream [GitHub Releases](https://github.com/gleebly/StreamDeck/releases/latest). A paired client can also discover a staged update from its PC host and download it directly over HTTPS using device authentication, a pinned TLS certificate, and BLAKE3 verification. After initial pairing and installation this LAN OTA path needs no SSH push to the Steam Deck. LAN OTA requires a staged compatible client and the host's HTTPS server to be available.

Automatic updates default to off: available updates are shown with an Update action. When enabled, downloads and verification run in the background. The host waits until idle to apply an automatic update; the client offers a Restart action in the launcher when ready. Both `~/.config/streamdeck/host.conf` and `~/.config/streamdeck/client.conf` accept `auto_update=on|off|true|false|1|0|yes|no`.

For releases, `scripts/package-release.sh` builds and packages binaries and checksums; `--no-build` uses existing release binaries and `--stage-ota` stages the client for LAN distribution. `scripts/host-install.sh` also stages an executable client found beside the host binary when installing the host.

### Monitors-Off Streaming (Virtual Display)

When physical monitors are powered on, StreamDeck leaves display layout untouched. When every physical monitor is switched off while a stream is active (with `--source auto` or `--source kwin`, on by default), the host creates a KWin virtual display (`1280×800` by default; configurable `640×360`–`3840×2160` in the desktop app or `virtual_size=WxH` in `host.conf`) and assigns it as primary if needed (`kscreen-doctor`). Once a physical monitor returns and stays connected for 2 seconds, the virtual display closes and streaming moves back automatically. When no viewer (Steam Deck or browser) is streaming, a virtual display automatically closes after 30 seconds idle.

Toggle live from the Desktop Companion App, the Steam Deck launcher drawer, or the CLI:
```bash
./scripts/streamdeck-ctl.sh                 # show current status
./scripts/streamdeck-ctl.sh web on|off|toggle
./scripts/streamdeck-ctl.sh virtual on|off|toggle
```

### Helper Scripts & Key File Locations

| Script | Purpose |
| :--- | :--- |
| `scripts/install-desktop-app.sh` | Build/install/uninstall `streamdeck-desktop`, icon, and `.desktop` entry |
| `scripts/deploy-to-steamdeck.sh` | Build matching client & host, deploy isolated SteamOS bundle (`--pair-on-deck`, `--native`, `--codec`) |
| `scripts/package-release.sh` | Package release binaries and checksums; optionally stage the LAN OTA client (`--stage-ota`, `--no-build`) |
| `scripts/host-autostart.sh` | Set up or remove (`--undo`) `streamdeck-host.service` |
| `scripts/streamdeck-ctl.sh` | Inspect or toggle `web` and `virtual` live via Unix socket (or offline in `host.conf`) |
| `scripts/setup-remote-host.sh` | Install user service and check Tailscale, ZeroTier, global IPv6, and UFW readiness |
| `scripts/host-launch-deck-session.sh` | Launch Steam Big Picture inside a locked `1280×800 @ 90 Hz` Gamescope session |
| `scripts/wifi-no-scan.sh` | Pin NetworkManager Wi-Fi profile to one BSSID (`--status`, `--bssid`, `--undo`) to prevent 5-minute roaming scans |
| `scripts/stream-report.sh` | Summarize `host.log` quality buckets (`--since`, `--until`, `--every`) |
| `scripts/bench.py` | Run loopback Wi-Fi simulations using `streamdeck-netsim` |

| Path | Description |
| :--- | :--- |
| `~/.config/streamdeck/host.conf` | Persistent host settings (`web`, `virtual_display`, `virtual_size`, `host_name`, `web_port`, `monitor`, `codec`, `max_bitrate_kbps`, `min_bitrate_kbps`, `audio`, `input`, `discoverable`, `auto_update`) |
| `~/.config/streamdeck/devices.json` | Paired native clients and per-device keys (mode `0600`) |
| `~/.config/streamdeck/host-id` | Stable 16-byte hex host identifier |
| `~/.config/streamdeck/psk` | Legacy shared pairing key (mode `0600`, used when deploying without `--pair-on-deck`) |
| `~/.config/streamdeck/web-clients` | Paired browser/TV clients (mode `0600`) |
| `~/.config/streamdeck/web-cert.pem` | Self-signed HTTPS certificate for the browser/TV server |
| `~/.config/streamdeck/hosts.json` | Client-side paired PCs and the quality picked for each in the drawer (mode `0600`) |
| `~/.config/streamdeck/client.conf` | Client-side remembered HUD, pacing, bitrate cap, UI mode, sharpness, and automatic updates |
| `~/.local/state/streamdeck/host.log` | Host runtime and 5-second `quality:` telemetry log (UTC) |
| `~/.config/streamdeck/client.log` | `streamdeck-client` runtime and `quality:` log (`$XDG_CONFIG_HOME/streamdeck/client.log`, UTC) |
| `~/Applications/streamdeck/client.log` | SteamOS launcher (`launch-streamdeck.sh`) stdout/stderr log |
| `$XDG_RUNTIME_DIR/streamdeck-host.sock` | User-only Unix control socket (mode `0600`) |
| `$XDG_RUNTIME_DIR/streamdeck-web-code` | Temporary active browser/TV pairing code |

---

## Architecture & UI Notes

### Workspace Layout

| Crate | Role |
| :--- | :--- |
| `streamdeck-proto` | Wire protocol (`PROTOCOL_VERSION = 2`), `AbrController`, `FramePacer`, Reed-Solomon FEC, `ChaCha20-Poly1305` input cipher, X25519/BLAKE3 pairing primitives, and Wi-Fi DSCP/link helpers |
| `streamdeck-host` | KWin/Portal/virtual display capture, VA-API encoder pipeline with `va_live` interposition, `RateGate`, `vram_guard`, Pulse/PipeWire Opus capture, `/dev/uinput` input & rumble, Steam library/shortcut discovery (`shortcuts.vdf` + cover art), device registry, control IPC, and HTTPS WebRTC browser/TV server |
| `streamdeck-client` | SDL2 + OpenGL zero-copy DMABuf video renderer (`gl_video.rs`), `Playout` pacer, `AudioBuffer` adaptive Opus playout, `recovery.rs` NACK logic, pure-Rust `ab_glyph` Noto Sans launcher/drawer/PC picker, and telemetry HUD |
| `streamdeck-desktop` | `tao` + `wry` desktop companion app serving embedded HTML/CSS/JS over `streamdeck://localhost/` with a strict CSP and no open TCP ports |
| `streamdeck-netsim` | Reproducible FIFO Wi-Fi link simulator (`near`, `nextroom`, `far`, `lossy`, `step`, `scan`) for benchmarking |

### Pipeline & UI Design
1. **Capture & frame selection:** KWin DMABuf frames pass through `RateGate`, prioritizing new pictures over PipeWire keepalive repeats and giving games below 90 fps proportionally more bits per frame.
2. **Color & encoding:** `vapostproc` converts to `P010_10LE` tagged `2:3:7:1` (BT.709 matrix/primaries with sRGB transfer curve so shadows are not washed out). `vah265enc` Main10 CBR uses `va_live` (`build.rs` exports `vaCreateBuffer` and `vaEndPicture`) to adjust bitrate live without keyframes, select Mesa's balanced preset with VBAQ, and disable CBR bit-stuffing.
3. **Packetization & transport:** Every UDP packet stays under 1232 bytes (`MAX_SHARD_PAYLOAD = 1140`) for IPv6/WireGuard/Tailscale/ZeroTier MTU safety without fragmentation, and carries DSCP `AF41` (`STREAMDECK_WIFI_PRIORITY=0` disables marking).
4. **Decode & playout:** `vah265dec` surfaces import directly into OpenGL via DMABuf with Lanczos scaling, proper chroma siting, and dithering (falling back to plane upload or SDL textures if unavailable). `Playout` adapts hold time to frame rhythm and jitter.
5. **Native client audio:** 10 ms 160 kbps Opus frames with previous-packet redundancy (`AudioFrameRedundant`) feed `AudioBuffer`, adapting playout delay (~18–54 ms at a 10 ms period) via waveform splicing.
6. **UI stack:** Dark-glass OLED design shared across the Steam Deck client (SDL2 primitives + embedded Noto Sans TTF via `ab_glyph`, zero FreeType/SDL2_ttf dependencies), the desktop companion app (WebView over custom protocol), and the TV browser page (zero external dependencies, overscan-safe viewport scaling, remote-first focus handling).

---

## Optimization Tips & Troubleshooting

1. **Disable Steam Deck Wi-Fi Power Management:** Enable *Settings → System → Enable Developer Mode*, then turn **off** *Settings → Developer → Enable Wifi Power Management* to prevent periodic Wi-Fi latency spikes.
2. **Use Ethernet on the host PC:** Keeps every video frame from crossing Wi-Fi airtime twice.
3. **Prevent 5-minute Wi-Fi roaming scans:** On multi-band SSIDs, run `./scripts/wifi-no-scan.sh` (or with `sudo` on Steam Deck) to pin NetworkManager to one BSSID while keeping the original profile as a fallback (`--undo` reverts).
4. **Cap games at 90 or 60 fps** when using a 120 Hz monitor to avoid uneven frame cadence.
5. **Pause background downloads:** Turn off *Allow downloads during gameplay* in Steam settings.
6. **VRAM pressure:** `vram_guard.rs` raises `dmem.low` protection where available (e.g. CachyOS) to keep encoder buffers in video memory; lowering game textures also helps if a game exceeds VRAM.

### Diagnosing Stutters with `stream-report.sh`

Both host (`~/.local/state/streamdeck/host.log`) and client (`~/.config/streamdeck/client.log`, plus `~/Applications/streamdeck/client.log` for SteamOS launcher stdout/stderr) emit a `quality:` line every 5 seconds (UTC). Summarize the latest session or a UTC time window:

```bash
./scripts/stream-report.sh
./scripts/stream-report.sh --since 14:30 --until 15:45 --every 1m
```

| Symptom in `quality:` logs | Likely cause |
| :--- | :--- |
| Host `longest wait: game` is high; `capture` and `GPU` are low | The game itself stalled |
| Host `capture` or `GPU` is high | GPU or compositor overload |
| Deck `queue` is high, or host frames `held back` | Wi-Fi stalled |
| Deck `rx` rate low / weak signal | Too far from the router or weak band |
| Short stalls at a fixed interval (such as every 20 minutes) | Router scanning other channels: set a fixed channel in its settings, or connect the PC by cable |
| Deck `sound` made up > a few hundred ms | Wi-Fi stalls longer than the audio jitter buffer |
| Host `receiving` tens of Mbps or more | Background download on the host PC |

---

## Testing & Benchmarking

```bash
# Workspace unit tests
cargo test --workspace

# Log summary script verification
./scripts/test-stream-report.sh

# Ignored GPU tests (run while nothing else is streaming)
SDL_VIDEODRIVER=offscreen cargo test --release -- --include-ignored --test-threads=1

# Ignored live KWin virtual display test (briefly adds/removes a display)
cargo test -p streamdeck-host virtual_output_comes_and_goes -- --ignored
```

Run reproducible Wi-Fi simulations on loopback with `scripts/bench.py` and `streamdeck-netsim`:

```bash
python3 scripts/bench.py --clip clip.y4m --profiles near,nextroom,far,lossy,step --runs 2
```

Simulated Witcher 3 reference run (65 Mbps cap, 20 s per run; baseline 1280×800 → current 1920×1080; simulation data, not live hardware measurements):

| Profile | Bitrate (before → now) | Freezes > 50 ms (before → now) | Longest gap (before → now) |
| :--- | :--- | :--- | :--- |
| `near` | 65 → 66 Mbps | 0 → 0 | 21–28 → 22–24 ms |
| `nextroom` | 25–26 → 43–49 Mbps | 3–4 → 0–5 | 82–133 → 48–123 ms |
| `far` | 6 → 13–15 Mbps | 25–27 → 25–30 | 102–284 → 71–139 ms |
| `lossy` | 6–7 → 64 Mbps | 0–1 → 0–3 | 48–57 → 43–63 ms |
| `step` | 15–18 → 26–32 Mbps | 3–4 → 0 | 595–1028 → 44–45 ms |

*(Remaining freezes in `far` reflect the radio stalls built into that simulation profile.)*

---

## Contributing

Contributions, bug reports, and pull requests are welcome at [github.com/gleebly/StreamDeck](https://github.com/gleebly/StreamDeck).

Before submitting a pull request:
1. Run `cargo test --workspace` and ensure all tests pass.
2. Run `./scripts/test-stream-report.sh` if modifying log formats or reporting scripts.
3. Keep protocol changes compatible or bump `PROTOCOL_VERSION` in `streamdeck-proto`.
4. Avoid logging or committing keys, pairing codes, PSKs, or local config files.

## License

- StreamDeck is released under the [MIT License](https://github.com/gleebly/StreamDeck/blob/main/LICENSE) © 2026 gleebly.
- Embedded Noto Sans fonts in `streamdeck-client` are licensed under the [SIL Open Font License 1.1](https://github.com/gleebly/StreamDeck/blob/main/crates/streamdeck-client/assets/fonts/OFL-LICENSE.txt).
