# DeckStream

An ultra-low-latency, WAN-first game streaming host & client built specifically for **Linux (AMD RX 7800 XT / VA-API) -> Steam Deck OLED (`1280×800 @ 90Hz`)** that works smoothly **both at home and over choppy remote Wi-Fi**.

## Why DeckStream beats Moonlight over remote Wi-Fi
| Bottleneck in Moonlight | How DeckStream solves it |
| :--- | :--- |
| **Fixed bitrate** causes bufferbloat & multi-second freezes when Wi-Fi dips | **Delay-Gradient ABR (`AbrController`)** detects RTT/jitter buildup *before* packets drop and updates the 7800 XT's `vaav1enc` / `vah265enc` bitrate & tight VBV (`cpb-size`) **live in `PLAYING` state** (45 Mbps on LAN -> smoothly down to 4–20 Mbps on choppy WAN). |
| **Bursty UDP frames** overflow Wi-Fi airtime buffers | **Sub-millisecond `FramePacer`** spreads each frame's shards evenly across a fraction of the 11ms frame window. |
| **Dropped packets freeze the image** until a huge keyframe arrives | **Adaptive GF(256) Reed-Solomon FEC** (0% overhead on clean LAN, auto-ramps up to 35% on lossy Wi-Fi) + fast rate-limited PLI recovery. |
| **Input lag spikes** when video queues up | **Dedicated AEAD-encrypted (`ChaCha20-Poly1305`) priority input channel** with automatic button-change duplication on lossy links -> injected directly into kernel `/dev/uinput` (Xbox 360 Controller + Mouse/Keyboard). |
| **Manual Home vs Remote switching & slow relays** | **Happy-Eyeballs Endpoint Racing** probes your LAN IP, direct public IPv6/IPv4, and Tailscale IP simultaneously on connect & after Steam Deck sleep/wake, picking the fastest direct UDP path automatically. |
| **Monitor resolution / refresh mismatch** | Native **KDE Plasma 6 `xdg-desktop-portal` ScreenCast** with `persist_mode = 2` (approve once) supporting **KWin Virtual Displays** (`--source virtual`) or physical monitors (`--source portal`), plus a `1280×800@90Hz` `gamescope` launcher. |

---

## Quick Start

### 1. Build (Release)
```bash
cd /home/pc/deckstream
cargo build --release
```

### 2. Start the Host on CachyOS (7800 XT)
```bash
# Recommended: KDE Portal (pick a monitor OR create a Virtual Display once; saved via restore_token)
./target/release/deckstream-host --source portal --codec av1

# Or force a dedicated KDE Virtual Display (like Apollo on Windows):
./target/release/deckstream-host --source virtual --codec av1

# Or quick test pattern benchmark (no GUI dialog):
./target/release/deckstream-host --source test --codec av1
```
On first run, a random pairing key (PSK) is generated at `~/.config/deckstream/psk` and printed in the logs.

> **Firewall / Remote Direct UDP:** Allow UDP port `47998` on your host firewall (and forward UDP `47998` on your router or use IPv6 direct) for zero-relay remote streaming. If remote Wi-Fi blocks direct IPv4/IPv6, DeckStream automatically races your Tailscale IP too.

### 3. Deploy to Steam Deck OLED
```bash
./scripts/deploy-to-steamdeck.sh deck@steamdeck
```
Then on the Steam Deck, add `~/Applications/deckstream/launch-deckstream.sh` as a **Non-Steam Game** and launch it right from Gaming Mode!

### Controls & Shortcuts
* **Toggle Live Telemetry HUD:** `LB + RB + View (Back)` on Steam Deck, or `F3` on keyboard.
* **Quit Stream Cleanly:** `LB + RB + Menu (Start) + View (Back)` on Steam Deck, or `Ctrl + Shift + Q` on keyboard.

### Important Steam Deck OLED & Host Tips
1. **Steam Deck Wi-Fi Power Saving:** Enable *Settings -> System -> Enable Developer Mode*, then in *Settings -> Developer* turn **OFF** *Enable Wifi Power Management*. (Eliminates SteamOS OLED's periodic 100–300ms Wi-Fi ping spikes.)
2. **Host Ethernet:** If your host PC can be plugged into Ethernet (`enp10s0`) or an eero node's Ethernet port instead of 5GHz Wi-Fi, you cut out half of the wireless airtime contention immediately.
3. **Virtual 1280×800@90Hz Gaming Session:** Run `./scripts/host-launch-deck-session.sh` to run Steam Big Picture inside a locked `1280×800 @ 90Hz` Gamescope session.
