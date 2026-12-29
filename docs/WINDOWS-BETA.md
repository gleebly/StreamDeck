# StreamDeck Windows Beta Guide

StreamDeck **Windows Beta** brings the **Desktop Companion App**, **Windows Host**, and **Windows Client** to Windows 10/11 (x64) via separate Host + Companion and Client installers, the all-in-one installer (`StreamDeck-Setup-x64.exe`), a portable ZIP bundle (`streamdeck-windows-x64.zip`), and a standalone PowerShell installer (`scripts/install-windows.ps1`).

---

## What's Included

| Component | Binary / File | Purpose |
| :--- | :--- | :--- |
| **Companion App** | `streamdeck-desktop.exe` | Manage host settings, view 6-digit pairing PINs, inspect paired devices, copy Quick Connect links/QR codes, and run diagnostics. |
| **Windows Host** | `streamdeck-host.exe` | Stream this Windows PC to a Steam Deck or another PC using DXGI Desktop Duplication, GPU hardware encoding (AMD AMF / NVIDIA NVENC / Intel QSV / Media Foundation), WASAPI2 loopback audio, and Steam library/shortcut discovery. |
| **Windows Client** | `streamdeck-client.exe` | Stream games from a Linux or Windows host to this Windows PC with the built-in Steam Game Launcher. |
| **Windows Installer** | `StreamDeck-Setup-x64.exe` | Inno Setup 6 installer with Start Menu/Desktop shortcuts, optional Host login autostart, optional Windows Firewall rules, and WebView2 check. |
| **Windows Beta Host Installer** | `StreamDeck-Host-Setup-x64-beta.exe` | Installs the Windows Host and Companion App. |
| **Windows Beta Client Installer** | `StreamDeck-Client-Setup-x64-beta.exe` | Installs the Windows Client with fullscreen and windowed Start Menu shortcuts. |
| **PowerShell Installer** | `scripts/install-windows.ps1` | Scripted install & uninstall for portable or CI-staged bundles. |

---

## Prerequisites

- **OS:** Windows 10 (1903+) or Windows 11, 64-bit (`x64`).
- **Microsoft Edge WebView2 Runtime:** Required by `streamdeck-desktop.exe`. Pre-installed on Windows 11 and most updated Windows 10 PCs. If missing, download the Evergreen Standalone Installer from Microsoft:
  <https://go.microsoft.com/fwlink/p/?LinkId=2124703>
- **Virtual Xbox 360 Controller (optional, Host mode only):** To expose a virtual Xbox 360 gamepad with force-feedback rumble when hosting games from Windows, install **ViGEmBus** and place `ViGEmClient.dll` alongside `streamdeck-host.exe`. Without it, mouse and keyboard input still work via Win32 `SendInput`.

---

## Installation & Removal

### Option 1 — Graphical Installers

Download the installer for your PC from GitHub Releases. Each installs per user under `%LOCALAPPDATA%\Programs`.

| Installer | Install folder and entry under **Windows Settings → Apps → Installed apps** |
| :--- | :--- |
| `StreamDeck-Setup-x64.exe` | `StreamDeck` · **StreamDeck (Windows Beta)** |
| `StreamDeck-Host-Setup-x64-beta.exe` | `StreamDeck Host` · **StreamDeck Host (Windows Beta)** |
| `StreamDeck-Client-Setup-x64-beta.exe` | `StreamDeck Client` · **StreamDeck Client (Windows Beta)** |

The separate Host and Client installers can coexist. All installers offer a desktop shortcut. The Host and all-in-one installers also offer Host login autostart and optional Windows Defender Firewall rules, which require elevation.

### Option 2 — PowerShell Installer (`scripts/install-windows.ps1`)

Unzip either `streamdeck-windows-x64.zip` or `streamdeck-windows-companion-x64.zip`, open PowerShell in the extracted folder, and run:

```powershell
# Standard install (Start Menu + Desktop shortcuts, Add/Remove Programs registration)
powershell -ExecutionPolicy Bypass -File .\install-windows.ps1

# Also configure Host login autostart and Windows Firewall rules (run PowerShell as Administrator for -Firewall)
powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -Autostart -Firewall

# Silent install without a Desktop shortcut
powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -NoDesktopShortcut -Silent
```

Uninstall cleanly:

```powershell
# Remove app, shortcuts, and registry entries (keeps config/keys)
powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -Uninstall

# Also purge saved configuration and paired device data (%APPDATA%\streamdeck & %LOCALAPPDATA%\streamdeck)
powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -Uninstall -PurgeConfig
```

---

## Away-from-Home Streaming (ZeroTier & Tailscale)

StreamDeck supports direct peer-to-peer streaming outside your home LAN over **ZeroTier** and **Tailscale**, as well as direct global IPv6:

1. Install **ZeroTier** or **Tailscale** on both your host PC and your Steam Deck / client device and join the same network.
2. When generating portable Windows client launchers on Linux (`./scripts/build-windows-bundle.sh`), the script automatically detects your host's LAN IPv4, global IPv6, **Tailscale** IPv4/IPv6, and **ZeroTier** (`zt*`) IPv4/IPv6 addresses and embeds them as `--host` endpoints for Happy-Eyeballs racing.
3. On a Windows host, allow the StreamDeck ports through **Windows Defender Firewall** (select the firewall task in `StreamDeck-Setup-x64.exe`, pass `-Firewall` to `install-windows.ps1` as Administrator, or run):

```powershell
New-NetFirewallRule -DisplayName "StreamDeck Native (UDP 47998)" -Direction Inbound -Action Allow -Protocol UDP -LocalPort 47998 -Profile Any
New-NetFirewallRule -DisplayName "StreamDeck Web (TCP 47990)" -Direction Inbound -Action Allow -Protocol TCP -LocalPort 47990 -Profile Any
New-NetFirewallRule -DisplayName "StreamDeck WebRTC (UDP 47991-47995)" -Direction Inbound -Action Allow -Protocol UDP -LocalPort 47991-47995 -Profile Any
```

---

## Building from Source

### Native Build on Windows (`scripts/build-windows.ps1`)

Prerequisites: Rust (`x86_64-pc-windows-msvc`), GStreamer MSVC x64 (Runtime + Development installers), SDL2 VC development archive, and optionally Inno Setup 6 (`ISCC.exe`).

```powershell
# Build portable bundle (dist\streamdeck-windows-x64 and dist\streamdeck-windows-x64.zip)
.\scripts\build-windows.ps1 -GstRoot "C:\gstreamer\1.0\msvc_x86_64" -Sdl2Root "C:\SDL2-2.32.4"

# Also compile the Host, Client, and all-in-one installers via Inno Setup 6
.\scripts\build-windows.ps1 -GstRoot "C:\gstreamer\1.0\msvc_x86_64" -Sdl2Root "C:\SDL2-2.32.4" -BuildInstaller
```

### Cross-Compiling from Linux

- **Companion App only** (`streamdeck-desktop.exe` — no GStreamer/SDL2 SDK needed, requires `cargo-xwin` and the `x86_64-pc-windows-msvc` target):
  ```bash
  ./scripts/build-windows-companion.sh
  ```
  Produces `dist/streamdeck-windows-companion-x64/` and `dist/streamdeck-windows-companion-x64.zip`.

- **Full Windows bundle** (Client + Host + Companion):
  ```bash
  ./scripts/build-windows-bundle.sh
  ```
  Requires the cached Windows GStreamer + SDL2 MSVC SDK in `$HOME/.cache/streamdeck-win-sdk` (or `STREAMDECK_WIN_SDK`).

---

## Known Windows Beta Limitations

- **Monitors-off virtual display:** Automatic virtual display creation when physical monitors power off uses KWin Wayland on Linux and is Linux-only. On Windows, keep a display or HDMI/DisplayPort dummy plug active when streaming headless.
- **Browser / Smart TV WebRTC host server:** The built-in HTTPS WebRTC server (`:47990`) uses Linux KWin capture and remains Linux-only in this release.
- **Host controller emulation:** Virtual Xbox 360 gamepad input on a Windows host requires the third-party **ViGEmBus** driver plus `ViGEmClient.dll` alongside `streamdeck-host.exe`.
