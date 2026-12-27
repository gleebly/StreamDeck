#!/usr/bin/env bash
# Cross-compile StreamDeck (Client + Host + Companion) for Windows x64 (MSVC) and build a
# 100% self-contained, zero-install portable folder + zip in dist/streamdeck-windows-x64(.zip).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
SDK="${STREAMDECK_WIN_SDK:-$HOME/.cache/streamdeck-win-sdk}"
if [[ -d "$SDK/sysroot/gstreamer/1.0/msvc_x86_64/lib/pkgconfig" ]]; then
  GST="$SDK/sysroot/gstreamer/1.0/msvc_x86_64"
else
  GST="$SDK/sysroot/PFiles64/gstreamer/1.0/msvc_x86_64"
fi
SDL="$SDK/sdl2/SDL2-2.32.4/lib/x64"
PC_DIR="$SDK/pkgconfig-cross"
OUT_DIR="$ROOT_DIR/dist/streamdeck-windows-x64"
ZIP_PATH="$ROOT_DIR/dist/streamdeck-windows-x64.zip"

if [[ ! -d "$GST/lib/pkgconfig" || ! -f "$SDL/SDL2.lib" ]]; then
  echo "ERROR: Windows MSVC SDK not found in $SDK." >&2
  exit 1
fi

rm -rf "$PC_DIR"
mkdir -p "$PC_DIR"
for f in "$GST/lib/pkgconfig/"*.pc; do
  sed -E "s|^prefix=.*|prefix=$GST|g" "$f" > "$PC_DIR/$(basename "$f")"
done

export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_PATH="$PC_DIR"
export PKG_CONFIG_LIBDIR="$PC_DIR"
export RUSTFLAGS="-L native=$SDL -L native=$GST/lib"

echo "=== 1. Cross-compiling streamdeck-client.exe, streamdeck-host.exe & streamdeck-desktop.exe (x86_64-pc-windows-msvc) ==="
(cd "$ROOT_DIR" && cargo xwin build --locked --release --target x86_64-pc-windows-msvc --workspace)

echo "=== 2. Staging portable Windows x64 bundle in $OUT_DIR ==="
rm -rf "$OUT_DIR" "$ZIP_PATH"
mkdir -p "$OUT_DIR/gst-plugins"

cp "$ROOT_DIR/target/x86_64-pc-windows-msvc/release/streamdeck-client.exe" "$OUT_DIR/"
cp "$ROOT_DIR/target/x86_64-pc-windows-msvc/release/streamdeck-host.exe" "$OUT_DIR/"
cp "$ROOT_DIR/target/x86_64-pc-windows-msvc/release/streamdeck-desktop.exe" "$OUT_DIR/"
cp "$ROOT_DIR/assets/streamdeck.ico" "$OUT_DIR/streamdeck.ico"
cp "$ROOT_DIR/scripts/install-windows.ps1" "$OUT_DIR/install-windows.ps1"
cp "$SDL/SDL2.dll" "$OUT_DIR/"
cp "$GST/bin/opus-0.dll" "$OUT_DIR/"

PLUGINS=(
  gstcoreelements.dll
  gstapp.dll
  gstvideoparsersbad.dll
  gstvideoconvertscale.dll
  gstvideorate.dll
  gstd3d11.dll
  gstamfcodec.dll
  gstnvcodec.dll
  gstqsv.dll
  gstmediafoundation.dll
  gstwasapi2.dll
  gstaudioconvert.dll
  gstaudioresample.dll
  gstopus.dll
  gstdav1d.dll
  gstplayback.dll
  gstwinscreencap.dll
  gstvideotestsrc.dll
  gstaudiotestsrc.dll
)

for p in "${PLUGINS[@]}"; do
  if [[ -f "$GST/lib/gstreamer-1.0/$p" ]]; then
    cp "$GST/lib/gstreamer-1.0/$p" "$OUT_DIR/gst-plugins/"
  else
    echo "  WARNING: plugin not found: $p"
  fi
done

echo "=== 3. Resolving & bundling all transitive Windows DLL dependencies (PE import audit) ==="
python3 - "$OUT_DIR" "$GST/bin" <<'PY'
import os, shutil, struct, sys

out_dir, gst_bin = sys.argv[1], sys.argv[2]

def pe_imports(path):
    data = open(path, 'rb').read()
    if data[:2] != b'MZ':
        return []
    pe_off = struct.unpack_from('<I', data, 0x3C)[0]
    if data[pe_off:pe_off+4] != b'PE\0\0':
        return []
    num_sec = struct.unpack_from('<H', data, pe_off + 6)[0]
    opt_sz = struct.unpack_from('<H', data, pe_off + 20)[0]
    opt_off = pe_off + 24
    magic = struct.unpack_from('<H', data, opt_off)[0]
    dd_off = opt_off + (112 if magic == 0x20B else 96)
    imp_rva, imp_sz = struct.unpack_from('<II', data, dd_off + 8)
    if imp_rva == 0:
        return []
    sec_off = opt_off + opt_sz
    secs = []
    for i in range(num_sec):
        s = sec_off + i * 40
        vsize, vaddr, rsize, rptr = struct.unpack_from('<IIII', data, s + 8)
        secs.append((vaddr, max(vsize, rsize), rptr))
    def rva_to_off(rva):
        for va, sz, rp in secs:
            if va <= rva < va + sz:
                return rp + (rva - va)
        return None
    off = rva_to_off(imp_rva)
    if off is None:
        return []
    dlls = []
    while True:
        ilt, ts, fwd, name_rva, iat = struct.unpack_from('<IIIII', data, off)
        off += 20
        if name_rva == 0 and ilt == 0:
            break
        noff = rva_to_off(name_rva)
        if noff is not None:
            end = data.index(b'\0', noff)
            dlls.append(data[noff:end].decode('ascii', 'ignore'))
    return dlls

# Index all available DLLs in gst_bin (case-insensitive)
gst_dlls = {fn.lower(): os.path.join(gst_bin, fn) for fn in os.listdir(gst_bin) if fn.lower().endswith('.dll')}

WIN_SYSTEM_PREFIXES = (
    'api-ms-win-', 'ext-ms-win-', 'kernel32', 'user32', 'gdi32', 'advapi32', 'shell32',
    'ole32', 'oleaut32', 'ws2_32', 'winmm', 'bcrypt', 'crypt32', 'secur32', 'shlwapi',
    'ntdll', 'msvcrt', 'ucrtbase', 'vcruntime', 'msvcp', 'concrt', 'imm32', 'version',
    'setupapi', 'cfgmgr32', 'd3d9', 'd3d11', 'd3d12', 'dxgi', 'dxva2', 'dwrite', 'd2d1', 'dwmapi',
    'mfplat', 'mfreadwrite', 'mfuuid', 'mf.dll', 'evr', 'avrt', 'mmdevapi', 'ksuser',
    'iphlpapi', 'dnsapi', 'rpcrt4', 'combase', 'comctl32', 'comdlg32', 'winhttp', 'wininet',
    'netapi32', 'userenv', 'powrprof', 'dbghelp', 'psapi', 'uxtheme', 'shcore', 'propsys',
    'runtimeobject', 'opengl32', 'glu32', 'dinput', 'xinput', 'hid', 'winspool', 'msimg32',
    'ncrypt', 'wldap32', 'normaliz', 'mpr', 'usp10', 'msacm32', 'dsound', 'strmiids',
    'quartz', 'amstrmid', 'wmcodecdspuuid', 'msdmo', 'd3dcompiler', 'nvcuda', 'cuda',
    'uiautomationcore', 'urlmon', 'dcomp'
)

def is_system_dll(name_low):
    return any(name_low.startswith(p) for p in WIN_SYSTEM_PREFIXES)

queue = []
for root, _, files in os.walk(out_dir):
    for f in files:
        if f.lower().endswith(('.exe', '.dll')):
            queue.append(os.path.join(root, f))

seen = set(os.path.basename(p).lower() for p in queue)
copied = 0
missing = set()

while queue:
    cur = queue.pop(0)
    for imp in pe_imports(cur):
        low = imp.lower()
        if low in seen or is_system_dll(low):
            continue
        if low in gst_dlls:
            dst = os.path.join(out_dir, os.path.basename(gst_dlls[low]))
            shutil.copy2(gst_dlls[low], dst)
            seen.add(low)
            queue.append(dst)
            copied += 1
        else:
            missing.add(imp)

print(f"  Copied {copied} transitive GStreamer/GLib DLLs into bundle root.")
if missing:
    print("  WARNING: Unresolved non-system DLL imports:", sorted(missing))
    sys.exit(1)
else:
    print("  PE IMPORT AUDIT PASSED: 0 missing non-system DLLs!")
PY

echo "=== 4. Generating ready-to-click Windows .bat launchers ==="
EMBED_HOST=0
for arg in "$@"; do
    case "$arg" in
        --embed-host) EMBED_HOST=1 ;;
        *) echo "ERROR: unknown argument: $arg (supported: --embed-host)" >&2; exit 1 ;;
    esac
done

CLIENT_CONN_ARGS=""
if [[ "$EMBED_HOST" -eq 1 ]]; then
    PSK_FILE="$HOME/.config/streamdeck/psk"
    if [[ ! -f "$PSK_FILE" ]]; then
        echo "ERROR: --embed-host requires $PSK_FILE to exist." >&2
        exit 1
    fi
    PSK="$(tr -d ' \r\n' < "$PSK_FILE")"
    if [[ -z "$PSK" ]]; then
        echo "ERROR: $PSK_FILE is empty." >&2
        exit 1
    fi

    LAN_IP="$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="src") print $(i+1)}' | head -n1 || true)"
    IPV6_IP="$(ip -6 addr show scope global -deprecated -tentative 2>/dev/null | awk '/inet6/ && $2 !~ /^f[cd][0-9a-f][0-9a-f]:/ {sub(/\/.*/, "", $2); print $2; exit}' || true)"
    TS_V4="$(tailscale ip -4 2>/dev/null | head -n1 || true)"
    TS_V6="$(tailscale ip -6 2>/dev/null | head -n1 || true)"
    ZT_V4="$(ip -4 -o addr show scope global 2>/dev/null | awk '$2 ~ /^zt/ {sub(/\/.*/, "", $4); print $4}' || true)"
    ZT_V6="$(ip -6 -o addr show scope global -deprecated -tentative 2>/dev/null | awk '$2 ~ /^zt/ && $4 !~ /^fe80:/ {sub(/\/.*/, "", $4); print $4}' || true)"

    HOST_ARGS=""
    [[ -n "$LAN_IP" ]] && HOST_ARGS+=" --host $LAN_IP"
    [[ -n "$IPV6_IP" ]] && HOST_ARGS+=" --host [$IPV6_IP]:47998"
    [[ -n "$TS_V4" ]] && HOST_ARGS+=" --host $TS_V4"
    [[ -n "$TS_V6" ]] && HOST_ARGS+=" --host [$TS_V6]:47998"
    for zt_ip in $ZT_V4; do
        HOST_ARGS+=" --host $zt_ip"
    done
    for zt_v6 in $ZT_V6; do
        HOST_ARGS+=" --host [$zt_v6]:47998"
    done
    CLIENT_CONN_ARGS="$HOST_ARGS --psk \"$PSK\""
    echo "  WARNING: --embed-host enabled; generated launchers contain local host IPs and PSK."
else
    echo "  Generating secret-free pair-on-client launchers (pass --embed-host for personal pre-paired builds)."
fi

cat > "$OUT_DIR/Start-StreamDeck-Client.bat" <<EOF
@echo off
setlocal
set "APP_DIR=%~dp0"
set "PATH=%APP_DIR%;%PATH%"
set "GST_PLUGIN_SYSTEM_PATH="
set "GST_PLUGIN_PATH=%APP_DIR%gst-plugins"
set "GST_REGISTRY_1_0=%APP_DIR%gst-registry.bin"
set "RUST_LOG=info"

"%APP_DIR%streamdeck-client.exe"$CLIENT_CONN_ARGS --codec hevc10 --fullscreen
if errorlevel 1 pause
EOF

cat > "$OUT_DIR/Start-StreamDeck-Client-Windowed.bat" <<EOF
@echo off
setlocal
set "APP_DIR=%~dp0"
set "PATH=%APP_DIR%;%PATH%"
set "GST_PLUGIN_SYSTEM_PATH="
set "GST_PLUGIN_PATH=%APP_DIR%gst-plugins"
set "GST_REGISTRY_1_0=%APP_DIR%gst-registry.bin"
set "RUST_LOG=info"

"%APP_DIR%streamdeck-client.exe"$CLIENT_CONN_ARGS --codec hevc10
if errorlevel 1 pause
EOF

cat > "$OUT_DIR/Start-StreamDeck-Host.bat" <<EOF
@echo off
setlocal
set "APP_DIR=%~dp0"
set "PATH=%APP_DIR%;%PATH%"
set "GST_PLUGIN_SYSTEM_PATH="
set "GST_PLUGIN_PATH=%APP_DIR%gst-plugins"
set "GST_REGISTRY_1_0=%APP_DIR%gst-registry-host.bin"
set "RUST_LOG=info"

echo Starting StreamDeck Windows Host (DXGI + WASAPI2 + Steam Launcher)...
"%APP_DIR%streamdeck-host.exe"
pause
EOF

cat > "$OUT_DIR/README-WINDOWS.txt" <<EOF
StreamDeck — Portable Windows x64 Edition (Companion + Client + Host)
=====================================================================

ZERO INSTALL REQUIRED! Unzip anywhere and double-click, OR install shortcuts
and autostart via PowerShell:
  powershell -ExecutionPolicy Bypass -File .\install-windows.ps1

0) COMPANION APP (streamdeck-desktop.exe):
   - Double-click streamdeck-desktop.exe to view host settings, paired devices,
     diagnostics, and Quick Connect addresses.
   - Requires Microsoft Edge WebView2 Runtime (built into Windows 11).

1) STREAM FROM A HOST PC TO WINDOWS (Client Mode):
   - Double-click: Start-StreamDeck-Client.bat (Fullscreen)
                or Start-StreamDeck-Client-Windowed.bat (Windowed)
   - No keys or addresses are baked into this bundle. Pick your PC from discovery
     or choose Enter Address (LAN / Tailscale / ZeroTier) and enter the 6-digit PIN
     shown on the host PC.
   - Opens the Moonlight-style Steam Game Launcher (Desktop + Steam + Non-Steam games).

2) STREAM FROM THIS WINDOWS PC TO STEAM DECK / WINDOWS (Host Mode):
   - Double-click: Start-StreamDeck-Host.bat
   - Uses DXGI Desktop Duplication + AMD AMF / NVIDIA NVENC / Intel QSV / Media Foundation
     + WASAPI2 loopback audio + Steam library & non-Steam shortcuts!
   - Optional for virtual Xbox 360 controller when hosting from Windows:
     Install ViGEmBus and place ViGEmClient.dll beside streamdeck-host.exe.
   - Allow UDP port 47998 in Windows Defender Firewall when prompted (or pass -Firewall
     to install-windows.ps1 in an elevated PowerShell).

CONTROLS:
  Launcher   : Arrows / WASD / D-Pad / Stick = Browse | Enter / A / Click = Launch
               Y = Quality Preset | LB/RB / Tab = Filter | C = Codec | R / X = Refresh | M / Menu = Settings | P / View = Switch PC | Esc / B = Quit
  In-Stream  : Ctrl+Shift+L or hold LB+RB+A = Return to Game Launcher
               F3 or LB+RB+View            = Cycle HUD (Compact -> Detailed -> Off)
               LB+RB+Up / Down             = Max Bitrate (5..120 Mbps)
               LB+RB+B                     = Pacing (Ultra Low-Lag -> Adaptive Smooth -> VSync)
               LB+RB+Y                     = Force Clean Keyframe
               hold LB+RB+X                = Reconnect / Re-race Fastest Path
               Ctrl+Shift+Q or hold LB+RB+Menu+View = Quit Cleanly
EOF

# Convert .bat and .txt to CRLF for clean Windows Notepad/cmd.exe compatibility
python3 - "$OUT_DIR" <<'PY'
import glob, os, sys
for pat in ("*.bat", "*.txt"):
    for p in glob.glob(os.path.join(sys.argv[1], pat)):
        data = open(p, "rb").read().replace(b"\r\n", b"\n").replace(b"\n", b"\r\n")
        open(p, "wb").write(data)
PY

echo "=== 5. Creating portable ZIP archive ==="
if command -v 7z >/dev/null 2>&1; then
  (cd "$ROOT_DIR/dist" && 7z a -tzip -mx=5 "$ZIP_PATH" streamdeck-windows-x64 >/dev/null)
elif command -v zip >/dev/null 2>&1; then
  (cd "$ROOT_DIR/dist" && zip -qr "$ZIP_PATH" streamdeck-windows-x64)
else
  echo "ERROR: Neither 7z nor zip is installed to create $ZIP_PATH" >&2
  exit 1
fi
echo ""
echo "DONE! Windows x64 portable bundle ready:"
du -sh "$OUT_DIR" "$ZIP_PATH"
ls -lh "$OUT_DIR/streamdeck-client.exe" "$OUT_DIR/streamdeck-host.exe" "$OUT_DIR/streamdeck-desktop.exe"
