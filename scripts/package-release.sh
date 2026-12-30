#!/usr/bin/env bash
# Package StreamDeck Linux release binaries, checksums, and manifest, with optional LAN OTA staging.
# Usage:
#   ./scripts/package-release.sh [--no-build] [--stage-ota] [--out-dir <dir>]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

NO_BUILD=0
STAGE_OTA=0
OUT_DIR="$ROOT_DIR/dist/release"

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Build and stage StreamDeck Linux release binaries, checksums, and manifest.json.

Options:
  --no-build       Skip 'cargo build --release' and package existing binaries under target/release/
  --stage-ota      Atomically stage streamdeck-client and its .version file for LAN OTA updates
  --out-dir <dir>  Output directory for release artifacts (default: $ROOT_DIR/dist/release)
  -h, --help       Show this help message and exit
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-build)
      NO_BUILD=1
      shift
      ;;
    --stage-ota)
      STAGE_OTA=1
      shift
      ;;
    --out-dir)
      if [[ $# -lt 2 || -z "${2}" ]]; then
        echo "Error: --out-dir requires a directory argument." >&2
        usage >&2
        exit 2
      fi
      OUT_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

VERSION="$(awk '
  /^\[workspace\.package\]/ { in_sec=1; next }
  /^\[/ { in_sec=0 }
  in_sec && /^[[:space:]]*version[[:space:]]*=/ {
    gsub(/.*=[[:space:]]*"|".*/, "")
    print
    exit
  }
' "$ROOT_DIR/Cargo.toml")"

if [[ -z "$VERSION" ]]; then
  echo "Error: failed to read [workspace.package] version from $ROOT_DIR/Cargo.toml" >&2
  exit 1
fi

RAW_ARCH="$(uname -m)"
case "$RAW_ARCH" in
  x86_64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *)
    echo "Error: unsupported architecture '$RAW_ARCH' (expected x86_64 or aarch64)" >&2
    exit 1
    ;;
esac
TARGET="linux-${ARCH}"

RELEASE_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/release"

if [[ "$NO_BUILD" -eq 0 ]]; then
  echo "Building release binaries for v${VERSION} (${TARGET})..."
  (cd "$ROOT_DIR" && cargo build --release -p streamdeck-host -p streamdeck-client -p streamdeck-desktop)
fi

for req in streamdeck-host streamdeck-client; do
  if [[ ! -f "$RELEASE_DIR/$req" ]]; then
    echo "Error: missing binary $RELEASE_DIR/$req (run without --no-build to build it)" >&2
    exit 1
  fi
done

STAGING_CLEANUP=()
cleanup_staging() {
  for f in "${STAGING_CLEANUP[@]}"; do
    rm -f -- "$f"
  done
}
trap cleanup_staging EXIT

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

STAGED_FILES=()
stage_binary() {
  local bin_name="$1"
  local src="$RELEASE_DIR/$bin_name"
  local dst_name="${bin_name}-${TARGET}"
  local dst="$OUT_DIR/$dst_name"
  STAGING_CLEANUP+=("$dst.new")
  cp "$src" "$dst.new"
  chmod 755 "$dst.new"
  mv -f "$dst.new" "$dst"
  STAGED_FILES+=("$dst_name")
}

stage_binary "streamdeck-host"
stage_binary "streamdeck-client"
if [[ -f "$RELEASE_DIR/streamdeck-desktop" ]]; then
  stage_binary "streamdeck-desktop"
else
  echo "Note: $RELEASE_DIR/streamdeck-desktop not found; skipping streamdeck-desktop-${TARGET}."
fi

STAGING_CLEANUP+=("$OUT_DIR/SHA256SUMS.tmp")
(
  cd "$OUT_DIR"
  sha256sum "${STAGED_FILES[@]}" > SHA256SUMS.tmp
  mv -f SHA256SUMS.tmp SHA256SUMS
)

HAS_BLAKE3=0
if command -v b3sum >/dev/null 2>&1; then
  STAGING_CLEANUP+=("$OUT_DIR/BLAKE3SUMS.tmp")
  (
    cd "$OUT_DIR"
    b3sum "${STAGED_FILES[@]}" > BLAKE3SUMS.tmp
    mv -f BLAKE3SUMS.tmp BLAKE3SUMS
  )
  HAS_BLAKE3=1
else
  echo "Note: b3sum not installed; skipping BLAKE3SUMS."
fi

STAGING_CLEANUP+=("$OUT_DIR/manifest.json.tmp")
{
  printf '{\n'
  printf '  "version": "%s",\n' "$VERSION"
  printf '  "target": "%s",\n' "$TARGET"
  printf '  "artifacts": [\n'
  for i in "${!STAGED_FILES[@]}"; do
    name="${STAGED_FILES[$i]}"
    size="$(wc -c < "$OUT_DIR/$name" | tr -d '[:space:]')"
    sha256="$(sha256sum "$OUT_DIR/$name" | awk '{print $1}')"
    comma=","
    if [[ "$i" -eq $((${#STAGED_FILES[@]} - 1)) ]]; then
      comma=""
    fi
    printf '    {\n'
    printf '      "name": "%s",\n' "$name"
    printf '      "size": %s,\n' "$size"
    printf '      "sha256": "%s"\n' "$sha256"
    printf '    }%s\n' "$comma"
  done
  printf '  ]\n'
  printf '}\n'
} > "$OUT_DIR/manifest.json.tmp"
mv -f "$OUT_DIR/manifest.json.tmp" "$OUT_DIR/manifest.json"

OTA_CLIENT="${XDG_DATA_HOME:-$HOME/.local/share}/streamdeck/updates/streamdeck-client"
OTA_VERSION="${OTA_CLIENT}.version"
if [[ "$STAGE_OTA" -eq 1 ]]; then
  mkdir -p "$(dirname "$OTA_CLIENT")"
  STAGING_CLEANUP+=("$OTA_CLIENT.new" "$OTA_VERSION.new")
  cp "$RELEASE_DIR/streamdeck-client" "$OTA_CLIENT.new"
  chmod 755 "$OTA_CLIENT.new"
  mv -f "$OTA_CLIENT.new" "$OTA_CLIENT"
  printf '%s\n' "$VERSION" > "$OTA_VERSION.new"
  mv -f "$OTA_VERSION.new" "$OTA_VERSION"
fi

echo ""
echo "Staged StreamDeck v${VERSION} (${TARGET}) in: $OUT_DIR"
for f in "${STAGED_FILES[@]}"; do
  echo "  - $f"
done
echo "  - SHA256SUMS"
if [[ "$HAS_BLAKE3" -eq 1 ]]; then
  echo "  - BLAKE3SUMS"
fi
echo "  - manifest.json"

if [[ "$STAGE_OTA" -eq 1 ]]; then
  echo ""
  echo "Staged LAN OTA client:"
  echo "  - $OTA_CLIENT"
  echo "  - $OTA_VERSION (v${VERSION})"
else
  echo ""
  echo "To stage LAN OTA for paired Steam Decks and PC clients (no SSH required):"
  echo "  $0 --no-build --stage-ota"
fi

echo ""
echo "To upload to a GitHub Release:"
if [[ "$HAS_BLAKE3" -eq 1 ]]; then
  echo "  gh release create v${VERSION} \"$OUT_DIR\"/*-${TARGET} \"$OUT_DIR/SHA256SUMS\" \"$OUT_DIR/BLAKE3SUMS\" \"$OUT_DIR/manifest.json\" --title \"v${VERSION}\""
else
  echo "  gh release create v${VERSION} \"$OUT_DIR\"/*-${TARGET} \"$OUT_DIR/SHA256SUMS\" \"$OUT_DIR/manifest.json\" --title \"v${VERSION}\""
fi
