# DeckStream

An ultra-low-latency, WAN-first game streaming host & client built specifically for **Linux (AMD RX 7800 XT / VA-API) -> Steam Deck OLED (90 Hz)** that works smoothly **both at home and over choppy remote Wi-Fi**.

## Why DeckStream beats Moonlight over remote Wi-Fi
| Bottleneck in Moonlight | How DeckStream solves it |
| :--- | :--- |
| **Fixed bitrate** causes bufferbloat & multi-second freezes when Wi-Fi dips | **Queue-based ABR (`AbrController`)** slows down only for a *standing* queue, not for random Wi-Fi loss, and retargets the encoder on the next frame without a keyframe (`va_live`). |
| **Bursty UDP frames** overflow Wi-Fi airtime buffers | **`FramePacer`** spreads each frame's shards across a fraction of the frame window. |
| **Dropped packets freeze the image** until a huge keyframe arrives | **Reed-Solomon FEC sized per frame** plus resends requested as soon as later packets prove a loss (`recovery.rs`). Encoded frames are never dropped on the host; a silent link pauses the encoder instead. |
| **Input lag spikes** when video queues up | **Dedicated AEAD-encrypted (`ChaCha20-Poly1305`) priority input channel** with automatic button-change duplication on lossy links -> injected directly into kernel `/dev/uinput` (Xbox 360 Controller + Mouse/Keyboard). |
| **Manual Home vs Remote switching & slow relays** | **Happy-Eyeballs Endpoint Racing** probes your LAN IP, direct public IPv6/IPv4, and Tailscale IP simultaneously on connect & after Steam Deck sleep/wake, picking the fastest direct UDP path automatically. |
| **Monitor resolution / refresh mismatch** | Captures the KWin monitor directly (or a portal / virtual display), streams at the monitor's aspect ratio, and the client scales and letterboxes. |

---

## Consumer Quick Start (Recommended)

### 1. Install the Desktop Companion App
```bash
./scripts/install-desktop-app.sh
```
This builds `deckstream-desktop`, installs it to `~/.local/bin`, and adds a **DeckStream** entry to your application menu (`--uninstall` removes it cleanly). From the desktop app you can:
- **Start, stop, restart** the host service and toggle **Start on login**.
- **Pair and manage devices** (Steam Decks, PCs, TVs, phones, and browsers) — see live incoming **6-digit PINs**, rename devices, or revoke access immediately (disconnecting any active stream).
- **Change host settings** without editing files: friendly PC name, LAN auto-discovery, preferred monitor, monitors-off streaming resolution, codec/bitrate limits, browser/TV streaming port, audio, and input.
- **Quick Connect & Diagnostics:** copy LAN/Tailscale addresses, scan a QR code for TVs/phones, verify VA-API hardware encoding and firewall ports, and inspect sanitized host logs.

### 2. Sync a Steam Deck (no SSH key or shared PSK needed)
Copy the Deck client bundle once in `pair-on-deck` mode:
```bash
./scripts/deploy-to-steamdeck.sh deck@steamdeck --pair-on-deck
```
Or launch `deckstream-client --fullscreen` directly with no `--host`/`--psk` flags. It automatically scans your LAN (with a controller-friendly on-screen keypad for manual/Tailscale addresses), shows a **6-digit PIN sync screen**, and saves each paired PC securely in `~/.config/deckstream/hosts.json`. From the redesigned OLED game launcher, press **Menu** to open the **Settings & PC Controls** drawer (quality, codec, bitrate, pacing, HUD, PC browser streaming, monitors-off streaming) or **View** to switch/pair PCs.

### 3. Connect a TV, Phone, or Browser
Open the QR code or `https://<PC's address>:47990` shown in the DeckStream Desktop App, pick a friendly label under **This device** (e.g. *Living Room TV*), and enter the 6-digit code shown in the desktop app or notification.

---

## Quick Start (CLI / Pre-Paired)

### 1. Build (Release)
```bash
cd /home/pc/deckstream
cargo build --release
```

### 2. Start the Host on CachyOS (7800 XT)
```bash
# Recommended: captures the main monitor without any dialog, 10-bit HEVC
./target/release/deckstream-host

# Or force a dedicated KDE Virtual Display (like Apollo on Windows):
./target/release/deckstream-host --source virtual

# Or quick test pattern benchmark (no GUI dialog):
./target/release/deckstream-host --source test
```
To have it start by itself whenever you log in, without a terminal, run `./scripts/host-autostart.sh` once (`--undo` removes it again). Only one host can run at a time; a second one says so and exits. The service runs an installed copy, `~/.local/lib/deckstream/deckstream-host`, so that building DeckStream does not change the host that the next login or reboot starts: the Deck's client has to come from the same build, and the deploy script below replaces both together.

On first run, a random pairing key (PSK) is generated at `~/.config/deckstream/psk`. The host prints it when started in a terminal, never to its log file.

> **Firewall / Remote Direct UDP:** Allow UDP port `47998` on your host firewall (and forward UDP `47998` on your router or use IPv6 direct) for zero-relay remote streaming. If remote Wi-Fi blocks direct IPv4/IPv6, DeckStream automatically races your Tailscale IP too.

### 3. Deploy to Steam Deck OLED
```bash
./scripts/deploy-to-steamdeck.sh deck@steamdeck
```
This rebuilds client and host, copies the client to the Deck, installs the host on the PC and restarts it, unless someone is streaming (then it says so). It streams at 1920×1080 by default; `--native` requests panel size instead (cheaper to decode, visibly softer). The Deck asks for the `deck` user's password (the one sudo uses in Desktop Mode, not the lock-screen PIN) unless your ssh key is on it: `ssh-copy-id deck@steamdeck` once puts it there. When they speak different protocol versions, the host log says which (`runs a different DeckStream build`), and a Deck whose client is newer than v2 shows it on screen instead of "unreachable".

Then on the Steam Deck, add `~/Applications/deckstream/launch-deckstream.sh` as a **Non-Steam Game** and launch it right from Gaming Mode!

### 4. Play on a TV (or in any browser)
Open `https://<the PC's address>:47990` in the TV's browser, for example `https://192.168.5.13:47990`. The browser warns about the certificate once: the host makes its own (`~/.config/deckstream/web-cert.pem`), and installing that file as trusted on the device removes the warning. The page has to be HTTPS because browsers show controllers only to secure pages. Plain `http://` on the same port is redirected.

The first time, *Show a code on the PC* puts a six-digit code in a notification on the PC (and so in the Deck's picture, if it is streaming). It is also in `$XDG_RUNTIME_DIR/deckstream-web-code`, never in the log. A code works only for the browser that asked for it (by its address), lives 5 minutes and allows 5 tries. Asking again within 30 seconds shows no new notification. After 5 wrong tries in an hour an address can no longer pair until the hour is up, and after 50 from all addresses together nobody can. Each new pairing shows a notification on the PC with the browser's name and address, so that one nobody here asked for is noticed. Paired browsers are listed in `~/.config/deckstream/web-clients`, one line each; delete a line to unpair it.

Controllers, three ways:
* **The Deck as controller and second screen** (like a Wii U): keep the Deck's own DeckStream session running and turn off *Controls on this screen* on the TV. The TV only watches, and no extra controller appears on the PC. The TV's sound arrives a little later than the Deck's, so mute one of them.
* **A controller connected to the TV** (or to whatever runs the browser) works through the browser's Gamepad API and appears on the PC as one more Xbox 360 controller. It rumbles where the browser supports that (Chrome-based browsers).
* **Keyboard and mouse**: with *Keyboard and mouse* on (on the start screen or in the menu), their keys reach the PC, and a click puts the pointer where you clicked. For games that turn the camera with the mouse, use *Capture the mouse* in the menu (Esc releases it). The setting starts off in TV browsers and on elsewhere.

**With a TV remote** (arrows, OK, Back) every screen works from the couch: the focus is a thick yellow frame, up and down choose, left and right change a setting, OK presses. Pairing takes the code from the remote's number keys or from the keypad on the page (arrows and OK); Back deletes a digit. The start screen has *Play* first, then picture, frames, bitrate, sound, controls and keyboard. While playing, Back opens a small menu (OK too, while keyboard keys stay on the TV): back to the game, sound, statistics, quality (picture, frames and bitrate; *Apply* reconnects with them, Back undoes them), keyboard and mouse, full screen and disconnect. Back closes it. While the PC cannot be reached the page says so and counts down to the next try; Back opens the menu there too.

Which keys reach the PC: only while a stream plays with *Controls on this screen* and *Keyboard and mouse* on, and no menu is open. Never the remote's own Back (BrowserBack, webOS 461, Tizen 10009) or `Ctrl + Shift + M`, which open the menu. Esc goes to the game while keyboard keys do, and is Back otherwise; held for a second it opens the menu either way, for remotes whose Back is Esc. The first key only a remote has (Back, a colour key) turns *Keyboard and mouse* off unless someone already chose. With it off, nothing from the remote or a magic remote's pointer reaches the game. Controllers on the TV are not affected by it.

The menu: hold `LB + RB + View`, press Back (or OK) on a TV remote, or press `Ctrl + Shift + M`.

The browser gets its own KWin capture and its own H.264 encoder (browsers cannot decode the Deck's HEVC 10-bit), sent over WebRTC with Opus sound. It runs next to a Deck session. The page tells the PC which H.264 profiles the browser decodes, and the PC encodes the best of them: High, then Constrained High, then Main, then Constrained Baseline, which every browser has but which needs the most bits for the same picture. Browsers that decode AV1 smoothly in hardware (as their MediaCapabilities report it) get AV1 instead, which needs about a third fewer bits than H.264 for the same picture, if the PC has GStreamer's AV1 RTP payloader: `sudo pacman -S gst-plugin-rsrtp` on Arch and CachyOS. Without it, or when AV1 fails to start, the stream stays H.264. The statistics in the menu name the codec in use, and the line that starts a browser stream in `host.log` says whether the browser decodes AV1 in hardware. Lost video packets are sent again; lost sound is not, because some TV browsers refuse a stream that resends sound. Instead, a browser that decodes RED (Chrome-based ones do) gets every packet of sound with the 10 ms before it in it as well (RFC 2198, as Chrome sends its own), so one lost packet is rebuilt from the next instead of made up: the sound's `lost` count in `host.log` stays, its `concealed` share drops. `host.log` says when a stream's sound carries RED. The Deck comes first. Both streams leave the PC over the same radio, so when the Deck's link backs up, or the browser reports more than 2% loss, the browser's encoder gives up 30% of its rate each second, down to a quarter of the rate picked on the page. After five calm seconds it takes back a sixteenth of that rate each second. The loss is counted from the browser's receiver reports, each report once. Rate changes cost no keyframe; should the PC fail to retarget the encoder live, `host.log` says so and the encoder's bitrate setting changes instead, at a keyframe each and at most once every five seconds. The rate on the page is the most it will use: pick a lower one if the TV is on Wi-Fi. Turn on the TV's game mode for the least delay. Only addresses on the local network, link-local addresses and Tailscale are served.

While a browser watches, `host.log` gets its own `Browser stream N quality:` line every five seconds, with what the PC sent, the round trip, the loss and how often the browser asked for resends and keyframes, then the browser's own report: pictures per second, pictures it dropped, freezes, decode time per picture, its jitter buffer and packets that never arrived. With a page from this version it adds the sound's part: the share of the sound the browser made up (`concealed`, heard as clicks or gaps) or stretched (heard as warble), its jitter buffer and lost packets. A few tenths of a percent is inaudible. The browser plays the sound as soon as it arrives instead of lining it up with the picture: lined up, every change in the picture's delay stretched the sound. At the end are the rate the browser's encoder has now (and the rate it is to reach, while it still lags behind) and how many of the five seconds it gave way. Many resend or keyframe asks with a healthy browser side point at Wi-Fi; dropped pictures or a long decode with little loss point at the TV itself. The line that starts the stream names the codecs the browser listed.

With a firewall, allow TCP 47990 (the page) and UDP 47991–47995 (the stream), for example `sudo ufw allow 47990/tcp` and `sudo ufw allow 47991:47995/udp`. `--web-port` moves the page; `--no-web` turns the browser client off for that run.

To turn the browser client on or off while the host runs, and keep that choice across restarts, use `./scripts/deckstream-ctl.sh web on|off|toggle` (`./scripts/deckstream-ctl.sh` alone shows the settings). Turning it off ends a browser stream that is playing and frees port 47990 at once. The choice is saved in `~/.config/deckstream/host.conf` (`web=on|off`). When the host is not running, the script changes that file and the host reads it at its next start. The script talks to the host over `$XDG_RUNTIME_DIR/deckstream-host.sock`, which only your user can open.

### 5. Monitors-off streaming (virtual display)
With any monitor on, nothing changes: the game shows on your main monitor and on the Deck, as always, and DeckStream never makes a virtual display or touches which display is the main one. Switch the monitors off at their power buttons while streaming and the Deck keeps showing the game: when the captured monitor is gone from KWin's outputs, no other monitor is left and the Deck or a browser is streaming, the host asks KWin for a virtual display of its own, 1280×800 like the Deck's screen, and streams that. With nobody streaming nothing is made, so the desktop is not rearranged for nothing; a Deck that connects with every monitor off gets the virtual display before its picture starts, at the right size. A browser cannot start a stream while every monitor is off and no virtual display exists yet (start the Deck first). A host that starts with every monitor off (at login, say) captures nothing yet: it looks for a monitor every 2 s and makes the virtual display only when the Deck connects. KWin moves the windows, the game too, onto the only display left. Should KWin not make the virtual display the main one by itself, the host does (`kscreen-doctor`).

Switch a monitor back on and, once it has stayed connected for 2 s (a waking monitor may come and go), the Deck sees the monitor again and only then is the virtual display closed: KWin puts the windows back on the physical monitor, still streaming to the Deck. A monitor that only goes to sleep (standby) stays listed by KWin, and then the host reopens that monitor as before instead of making a virtual display. If another monitor is still on, the Deck gets that one instead, and goes back to the main monitor (or the `--monitor` one) once that has been listed again for 2 s, at most once every 5 s, so a monitor that wakes up after the others does not leave the Deck on the wrong one. A main monitor that is listed but will not open yet is tried again after 5, 10, 30, then every 60 s, starting over at 5 s whenever the outputs change. Without `--monitor`, making another display the main one in KDE's display settings moves the Deck to it after 2 s. With `--monitor`, the Deck shows that monitor whenever KWin lists it, else the main one; any monitor still keeps the virtual display away, and any monitor back for 2 s ends it. Browser streams started afterwards show whatever the Deck shows; one that was showing the virtual display ends when it closes, so start it again. When streaming ends while the virtual display is in use, it stays until a monitor is back, rather than come and go with each connection.

A fullscreen game changes between the monitor's resolution and 1280×800 when it moves; a streaming Deck switches over without reconnecting but keeps the picture's shape, so reconnect (hold `LB + RB + X`) for a picture without bars or stretching. When KWin cannot make a virtual display, or closes it within 10 s, `host.log` says why, the host keeps trying the monitor every 2 s and the virtual display again every 10 s.

It is on by default. `./scripts/deckstream-ctl.sh virtual off` turns it off (`on` and `toggle` too), saved as `virtual_display=on|off` in `~/.config/deckstream/host.conf`. Turned off while the virtual display is in use, the Deck goes back to a monitor if one is on, or the virtual display simply closes. `virtual_size=WxH` in the same file changes the size (640×360 up to 3840×2160; anything else keeps 1280×800), from the next time a virtual display is made. It needs the host's own KWin capture (`--source auto`, the default, or `kwin`); with another `--source` the setting is only saved, and the script says so. The host checks KWin's outputs once a second on a thread of its own. When the host stops, KWin removes its virtual display.

The live test of the virtual display adds a display to the desktop for a moment, so it is ignored by default and run by hand while nobody streams: `cargo test -p deckstream-host virtual_output_comes_and_goes -- --ignored`.

### Controls & Shortcuts
In the launcher (the game grid):
* **Browser client on/off:** press `View` on its own, `B` on a keyboard, or tap the `BROWSER:` pill in the header. Turning it off ends a browser stream that is playing.
* **Monitors-off streaming on/off:** press `Menu` on its own, `V` on a keyboard, or tap the `MONITORS OFF:` pill (`M-OFF:` in narrow windows). With it on, the host keeps streaming on a virtual output while the PC's monitors are switched off, and goes back to the monitor when it returns (the host's `virtual` setting).
* Both pills show what the PC has right now (`ON` green, `OFF` grey), read when the launcher opens and every 20 s. `?` means the PC has not answered: a host from before December 20, 2026 never does, and everything else works as before. A change that fails shows the PC's reason at the top. These are the same settings as `./scripts/deckstream-ctl.sh web|virtual` and `~/.config/deckstream/host.conf`, and are remembered there. `View` and `Menu` act when released, and not at all as part of `LB + RB + Menu + View`.
* **Quality / codec / refresh / quit:** `Y`, `LB` or `RB`, `X`, `B` (or tap their pills).

While streaming:
* **Touchscreen and trackpads:** the PC's pointer goes exactly where the Deck's is in the picture, on the streamed monitor only. A touch puts it under your finger, and with Steam's default touchscreen setting a tap is a left click and dragging drags. The Deck hides its own pointer; the one you see is the PC's. Games that hold on to the mouse still get its motion. Positions need host and Deck from December 13, 2026 on; a Windows host still moves the pointer by motion only.
* **Toggle Live Telemetry HUD:** `LB + RB + View (Back)` on Steam Deck, or `F3` on keyboard. `GAME nFPS` is what the game itself produces; the stream cannot look smoother than that.
* **Frame pacing:** `LB + RB + B` cycles Adaptive Smooth (default), VSync and Ultra Low-Lag.
* **Live bitrate cap:** `LB + RB + D-Pad Up / Down`.
* **Back to the launcher:** hold `LB + RB + A`. **Reconnect:** hold `LB + RB + X`.
* **Quit Stream Cleanly:** hold `LB + RB + Menu (Start) + View (Back)` on Steam Deck, or `Ctrl + Shift + Q` on keyboard.

The three that leave the game need to be held for most of a second, so that they do not fire by accident in play. HUD, pacing and bitrate cap are remembered in `~/.config/deckstream/client.conf` on the Deck.

### Important Steam Deck OLED & Host Tips
1. **Steam Deck Wi-Fi Power Saving:** Enable *Settings -> System -> Enable Developer Mode*, then in *Settings -> Developer* turn **OFF** *Enable Wifi Power Management*. (Eliminates SteamOS OLED's periodic 100–300ms Wi-Fi ping spikes.)
2. **Host Ethernet:** With the PC on Wi-Fi too, every frame crosses the air twice. A cable from the PC to the router removes one of the two.
3. **Wi-Fi scans:** If your router uses one name for several bands, NetworkManager scans for a better one every five minutes, and the stream stutters for about five seconds (stalls of up to 200 ms, measured here on both machines). `./scripts/wifi-no-scan.sh` stops that by pinning a second connection profile to the radio in use; run it on the PC if that is on Wi-Fi, and with `sudo` on the Deck. `--undo` reverts it. With both on Wi-Fi, keep them on different bands: 6 GHz for the Deck beat the stronger 5 GHz signal that the PC was using.
4. **Virtual 1280×800@90Hz Gaming Session:** Run `./scripts/host-launch-deck-session.sh` to run Steam Big Picture inside a locked `1280×800 @ 90Hz` Gamescope session.
5. **Cap games at 90 fps** (or 60) when the monitor runs at 120 Hz. Uncapped, one in four frames has to be skipped, which is visible in smooth camera pans.
6. **Steam updates on the PC:** in Steam's *Settings -> Downloads*, turn off *Allow downloads during gameplay*. Here a 2 GB update during play raised the stutters from under one a minute to six, and an 11 GB one to about forty, until it finished.
7. **Video memory:** A game that wants more than the card has freezes while the driver moves textures to system memory, and the stream faithfully shows it. Lower texture settings, or close browsers and launchers on the PC. The encoder itself is kept in video memory where the kernel's `dmem` controller is available to user services (`vram_guard.rs`; CachyOS sets that up).

## If the PC's own mouse stops responding
The host drives a virtual mouse and keyboard. The Deck repeats what is held ten times a second, and the host lets go of everything after 0.7 s without input, so neither can stay pressed after a lost message (versions before 10 December 2026 could leave a button down until the stream was closed). To rule DeckStream out, quit the stream on the Deck or stop the host. Keys that act on the PC itself never get through: power, sleep, suspend and wake, the radio switches (Wi-Fi, Bluetooth, airplane mode), and PrintScreen while Alt is down, which would be the kernel's SysRq (Alt+SysRq+B reboots at once).

## When it stutters
Both sides write a `quality:` line every five seconds: the host to `~/.local/state/deckstream/host.log`, the Deck to `~/Applications/deckstream/client.log`. Times are UTC.

| What the lines say | Where the problem is |
| :--- | :--- |
| Host `longest wait: game` is high, `capture` and `GPU` are not | The game itself stuttered |
| Host `capture` or `GPU` is high | The PC's graphics card or compositor was overloaded |
| Deck `queue` is high, or host frames `held back` | Wi-Fi stalled |
| Deck `rx` below about 130M (here: −82 dBm and weaker on 6 GHz) | Too far from the router. A third of all 5 s windows had a stall over 100 ms, against 1–5% on a better link |
| Pairs of Wi-Fi stalls some 20 s apart, at a fixed interval | The router is checking other channels, one band after the other (every 20 minutes here). Only its own settings can stop that. The Deck waits for what the router held back, so each should cost about 0.2 s; `dropped` above 0 in the same line means frames really were lost |
| Deck `sound` made up more than a few hundred ms | Wi-Fi stalls longer than the 60 ms the sound can wait |
| Host `receiving` tens of Mbps or more | Something on the PC is downloading (a Steam update, say) over the same Wi-Fi |

`scripts/stream-report.sh` sums the host's log up per 5 minutes, one row for the Deck and one for the browser (medians; max for counts like `held back`), followed by the sessions, restarts and warnings of the same time, with repeats folded into one line. Without arguments it shows the last session; `--since 14:30 --until 15:45` picks a range (UTC, the most recent such time in the log), `--every 1m` finer buckets. `scripts/test-stream-report.sh` checks it against `scripts/testdata/host-sample.log`.

When the picture stands still for 1.5 s, the Deck says why at the bottom of the screen: nothing arrives from the PC, the Wi-Fi delays or loses it, or the PC sends no new picture. After 4.5 s without any packet it reconnects by itself. Once in six days here, the Deck's Wi-Fi stopped hearing the router for 80 s although the signal was strong; then SteamOS reconnected, and streaming worked again.

## How the picture gets to the Deck
1. **Capture:** KWin hands over DMABufs. `RateGate` picks the frames to encode: new pictures always win over PipeWire's repeats of the last one, and games below 90 fps get proportionally more bits per frame.
2. **Convert:** `vapostproc` to P010, tagged `2:3:7:1` (BT.709 matrix, **sRGB transfer**). Plain `bt709` re-encodes the gamma curve and washes out shadows. Do not use its `add-borders`: it distorts the aspect ratio.
3. **Encode:** `vah265enc` Main10 CBR. `va_live` interposes libva to change the bitrate live, select Mesa's balanced preset with VBAQ, and turn off CBR filler data (simple pictures were 99% padding).
4. **Decode and draw:** `vah265dec` surfaces are imported into OpenGL without copying (`gl_video.rs`), then scaled with Lanczos, correctly sited chroma and dithering. If that is unavailable the client falls back to uploading planes, then to SDL textures.
5. **Send:** every packet, both ways, is marked DSCP AF41, which Wi-Fi sends in its video class, ahead of downloads in the best-effort class. During a 450 Mbps download on the PC, its round trip to the router took 13–18 ms (worst 155–211 ms) unmarked and 6 ms (worst 18–22 ms) marked. `DECKSTREAM_WIFI_PRIORITY=0` turns the marking off.
6. **Pacing:** `Playout` holds frames a few milliseconds, only as long as the host's frame rhythm and the measured network jitter require.

## How the sound gets to the Deck
10 ms Opus packets, each carrying the previous one again. `AudioBuffer` plays them from the sound card's own thread, just far enough behind the fastest recent packet to cover the link's jitter (about 20 to 70 ms). It changes that delay by splicing a few milliseconds where the waveform repeats, and lets Opus bridge what arrives too late. In a simulation with real Opus and stalls like those measured at home, the average delay fell from 51 to 32 ms and the clicks from 7 a minute to none, with about as much sound missing (350 ms a minute).

## Measuring changes
`scripts/bench.py` streams a raw `.y4m` game clip through `deckstream-netsim`, a reproducible Wi-Fi model, on loopback only:
```bash
python3 scripts/bench.py --clip clip.y4m --profiles near,nextroom,far,lossy,step --runs 2
```
The `scan` profile imitates a router that checks other channels, every 2.5 s instead of every 20 minutes. Over 40 s the longest freeze fell from 469 to 228 ms and the keyframe requests from 15 to none when the Deck stopped giving up on frames during a silence. Never benchmark while somebody is streaming: it competes for the same GPU.

Witcher 3 clip, 65 Mbps cap, per 20 s run. "Before" is the original code at 1280×800, "now" is 1920×1080:

| Profile | Bitrate before → now | Freezes over 50 ms before → now | Longest gap before → now |
| :--- | :--- | :--- | :--- |
| near | 65 → 66 Mbps | 0 → 0 | 21–28 → 22–24 ms |
| nextroom | 25–26 → 43–49 Mbps | 3–4 → 0–5 | 82–133 → 48–123 ms |
| far | 6 → 13–15 Mbps | 25–27 → 25–30 | 102–284 → 71–139 ms |
| lossy | 6–7 → 64 Mbps | 0–1 → 0–3 | 48–57 → 43–63 ms |
| step (walking away) | 15–18 → 26–32 Mbps | 3–4 → 0 | 595–1028 → 44–45 ms |

The remaining freezes in `far` are the radio stalls built into that profile.

Run-to-run noise is considerable and a busy PC distorts results, so alternate builds (`BENCH_BIN=dir`) when comparing. These are simulations, not measurements on a Deck.

GPU tests are ignored by default:
```bash
SDL_VIDEODRIVER=offscreen cargo test --release -- --include-ignored --test-threads=1
```

## License
[MIT](LICENSE) — free to use, copy, modify, and distribute with attribution.
