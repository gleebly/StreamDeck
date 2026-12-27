#!/usr/bin/env bash
# Cross-compile the StreamDeck Desktop Companion App (streamdeck-desktop.exe) for Windows x64 (MSVC)
# and stage a portable companion bundle + zip in dist/streamdeck-windows-companion-x64(.zip).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_DIR="$ROOT_DIR/dist/streamdeck-windows-companion-x64"
ZIP_PATH="$ROOT_DIR/dist/streamdeck-windows-companion-x64.zip"
TARGET_EXE="$ROOT_DIR/target/x86_64-pc-windows-msvc/release/streamdeck-desktop.exe"

if ! command -v cargo-xwin >/dev/null 2>&1; then
  echo "ERROR: cargo-xwin is required. Install with: cargo install cargo-xwin" >&2
  exit 1
fi

echo "=== 1. Cross-compiling streamdeck-desktop.exe (x86_64-pc-windows-msvc) ==="
(cd "$ROOT_DIR" && cargo xwin build --locked --release --target x86_64-pc-windows-msvc -p streamdeck-desktop)

if [[ ! -f "$TARGET_EXE" ]]; then
  echo "ERROR: Built binary not found at $TARGET_EXE" >&2
  exit 1
fi

echo "=== 2. Staging Windows Companion bundle in $OUT_DIR ==="
rm -rf "$OUT_DIR" "$ZIP_PATH"
mkdir -p "$OUT_DIR"

cp "$TARGET_EXE" "$OUT_DIR/streamdeck-desktop.exe"
cp "$ROOT_DIR/assets/streamdeck.ico" "$OUT_DIR/streamdeck.ico"
cp "$ROOT_DIR/scripts/install-windows.ps1" "$OUT_DIR/install-windows.ps1"

echo "=== 3. Running PE import audit on streamdeck-desktop.exe ==="
python3 - "$OUT_DIR/streamdeck-desktop.exe" "$ROOT_DIR/target/x86_64-pc-windows-msvc/release" <<'PY'
import os, shutil, struct, sys

exe_path, target_release_dir = sys.argv[1], sys.argv[2]
out_dir = os.path.dirname(exe_path)

def pe_imports(path):
    with open(path, 'rb') as f:
        data = f.read()
    if data[:2] != b'MZ':
        raise ValueError(f"Not a valid PE file: {path}")
    pe_off = struct.unpack_from('<I', data, 0x3C)[0]
    if data[pe_off:pe_off+4] != b'PE\0\0':
        raise ValueError(f"Invalid PE signature: {path}")
    num_sec = struct.unpack_from('<H', data, pe_off + 6)[0]
    opt_sz = struct.unpack_from('<H', data, pe_off + 20)[0]
    opt_off = pe_off + 24
    magic = struct.unpack_from('<H', data, opt_off)[0]
    dd_off = opt_off + (112 if magic == 0x20B else 96)
    imp_rva, _imp_sz = struct.unpack_from('<II', data, dd_off + 8)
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
        ilt, _ts, _fwd, name_rva, _iat = struct.unpack_from('<IIIII', data, off)
        off += 20
        if name_rva == 0 and ilt == 0:
            break
        noff = rva_to_off(name_rva)
        if noff is not None:
            end = data.index(b'\0', noff)
            dlls.append(data[noff:end].decode('ascii', 'ignore'))
    return dlls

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

imports = pe_imports(exe_path)
print("  PE imports:", ", ".join(imports) if imports else "(none)")

missing = []
for imp in imports:
    low = imp.lower()
    if low.startswith('webview2loader'):
        # Check if WebView2Loader.dll was emitted dynamically by webview2-com-sys
        found = None
        for root, _, files in os.walk(target_release_dir):
            for fn in files:
                if fn.lower() == low:
                    found = os.path.join(root, fn)
                    break
            if found:
                break
        if found:
            shutil.copy2(found, os.path.join(out_dir, os.path.basename(found)))
            print(f"  Copied dynamic {os.path.basename(found)} into bundle.")
        else:
            print(f"  WARNING: {imp} is dynamically imported and was not found in {target_release_dir}!")
            missing.append(imp)
    elif not is_system_dll(low) and not os.path.exists(os.path.join(out_dir, imp)):
        missing.append(imp)

if missing:
    print("  ERROR: Unresolved non-system DLL imports:", sorted(missing), file=sys.stderr)
    sys.exit(1)

print("  PE IMPORT AUDIT PASSED: 0 unresolved non-system DLLs (WebView2Loader statically linked or bundled).")
PY

echo "=== 4. Writing README-WINDOWS-BETA.txt (CRLF) ==="
cat > "$OUT_DIR/README-WINDOWS-BETA.txt" <<'EOF'
StreamDeck Companion App — Windows Beta (x64)
=============================================

WHAT IS INCLUDED:
  - streamdeck-desktop.exe : StreamDeck Desktop Companion App
  - streamdeck.ico         : Multi-resolution Windows icon
  - install-windows.ps1    : PowerShell installer / uninstaller

PREREQUISITES:
  - Windows 10 or Windows 11 (x64)
  - Microsoft Edge WebView2 Runtime (pre-installed on Windows 11; if missing on Windows 10,
    download Evergreen Standalone Installer from:
    https://go.microsoft.com/fwlink/p/?LinkId=2124703)

QUICK INSTALL (PowerShell):
  Right-click in this folder -> Open in Terminal, then run:
    powershell -ExecutionPolicy Bypass -File .\install-windows.ps1

  To uninstall later (or use Windows Settings -> Installed apps):
    powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -Uninstall

NOTE:
  This package contains the Companion App (streamdeck-desktop.exe) only.
  For the full Windows bundle including streamdeck-host.exe and streamdeck-client.exe,
  use the StreamDeck-Setup-x64.exe installer or streamdeck-windows-x64.zip bundle.
EOF

python3 - "$OUT_DIR/README-WINDOWS-BETA.txt" <<'PY'
import sys
p = sys.argv[1]
data = open(p, "rb").read().replace(b"\r\n", b"\n").replace(b"\n", b"\r\n")
open(p, "wb").write(data)
PY

echo "=== 5. Creating companion ZIP archive ==="
if command -v 7z >/dev/null 2>&1; then
  (cd "$ROOT_DIR/dist" && 7z a -tzip -mx=5 "$ZIP_PATH" streamdeck-windows-companion-x64 >/dev/null)
elif command -v zip >/dev/null 2>&1; then
  (cd "$ROOT_DIR/dist" && zip -qr "$ZIP_PATH" streamdeck-windows-companion-x64)
else
  echo "ERROR: Neither 7z nor zip is installed to create $ZIP_PATH" >&2
  exit 1
fi

echo ""
echo "DONE! Windows Companion x64 bundle ready:"
du -sh "$OUT_DIR" "$ZIP_PATH"
ls -lh "$OUT_DIR/streamdeck-desktop.exe"
