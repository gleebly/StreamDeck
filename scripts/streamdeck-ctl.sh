#!/usr/bin/env bash
# Change StreamDeck host settings: live through the running host's control socket, or in
# ~/.config/streamdeck/host.conf when the host is not running (they then apply at its next start).
#
#   ./scripts/streamdeck-ctl.sh                         show the settings
#   ./scripts/streamdeck-ctl.sh web on|off|toggle       serve the browser client (https://<this PC>:47990) or not
#   ./scripts/streamdeck-ctl.sh virtual on|off|toggle   monitors-off streaming: a virtual display for the Deck while
#                                                       every monitor is switched off (on by default)
set -euo pipefail

usage() {
    echo "usage: $0 [status | web <on|off|toggle> | virtual <on|off|toggle>]" >&2
    exit 2
}

case "${1:-status}" in
    status) [[ $# -le 1 ]] || usage; command=status ;;
    web | virtual)
        [[ $# -eq 2 ]] || usage
        case "$2" in on | off | toggle) ;; *) usage ;; esac
        command="$1 $2"
        ;;
    -h | --help) usage ;;
    *) usage ;;
esac

if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
    socket="$XDG_RUNTIME_DIR/streamdeck-host.sock"
else
    socket="/tmp/streamdeck-host-$(id -u).sock"
fi
config="${XDG_CONFIG_HOME:-$HOME/.config}/streamdeck/host.conf"

# Asks the running host, or falls back to host.conf when no host listens on the socket.
python3 - "$socket" "$command" "$config" <<'PY'
import os, secrets, socket, sys

path, command, config = sys.argv[1], sys.argv[2], sys.argv[3]

def show(line):
    line, _, note = line.partition(" note: ")
    fields = dict(f.split("=", 1) for f in line.split() if "=" in f)
    print(f"Browser client : {fields.get('web', '?')}")
    print(f"Virtual display: {fields.get('virtual', '?')} (monitors-off streaming)")
    if fields.get("fallback") == "active":
        print("                 in use now: the monitors are off and the Deck sees the virtual display")
    if note:
        print(f"Note: {note}")

def offline():
    """No host runs: read and change host.conf the way the host does (atomically, junk ignored). Lines for other
    settings (virtual_size, say) are kept as they are."""
    truth = {"on": True, "true": True, "1": True, "off": False, "false": False, "0": False}
    settings = {"web": True, "virtual_display": True}
    others = []
    try:
        with open(config) as f:
            for line in f:
                key, sep, value = line.partition("=")
                key, value = key.strip(), truth.get(value.strip().lower())
                if sep and key in settings:
                    if value is not None:
                        settings[key] = value
                elif line.strip():
                    others.append(line.rstrip("\r\n"))
    except FileNotFoundError:
        pass
    words = command.split()
    if words[0] != "status":
        key = "web" if words[0] == "web" else "virtual_display"
        settings[key] = {"on": True, "off": False, "toggle": not settings[key]}[words[1]]
        parent = os.path.dirname(config)
        if parent:
            os.makedirs(parent, mode=0o700, exist_ok=True)
        tmp = f"{config}.tmp.{os.getpid()}.{secrets.token_hex(8)}"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            os.fchmod(fd, 0o600)
            payload = "".join(
                [f"{k}={'on' if settings[k] else 'off'}\n" for k in ("web", "virtual_display")]
                + [f"{line}\n" for line in others]
            ).encode()
            view = memoryview(payload)
            while view:
                written = os.write(fd, view)
                view = view[written:]
            os.fsync(fd)
            os.close(fd)
            fd = -1
            os.replace(tmp, config)
        except Exception:
            if fd != -1:
                try:
                    os.close(fd)
                except OSError:
                    pass
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
    print(f"The StreamDeck host is not running; {'saved to' if words[0] != 'status' else 'read from'} {config}")
    if words[0] != "status":
        print("It applies when the host next starts.")
    show(f"web={'on' if settings['web'] else 'off'} virtual={'on' if settings['virtual_display'] else 'off'}")

conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
conn.settimeout(10)
try:
    conn.connect(path)
except (FileNotFoundError, ConnectionRefusedError):
    conn.close()
    offline()
    sys.exit(0)
except OSError as e:
    print(f"Could not reach the host at {path}: {e}", file=sys.stderr)
    sys.exit(1)

try:
    with conn:
        conn.sendall((command + "\n").encode())
        reply = b""
        while not reply.endswith(b"\n") and len(reply) < 4096:
            chunk = conn.recv(1024)
            if not chunk:
                break
            reply += chunk
except OSError as e:
    print(f"The host did not answer: {e}", file=sys.stderr)
    sys.exit(1)
line = reply.decode(errors="replace").strip()
if line.startswith("ok "):
    show(line[3:])
    sys.exit(0)
print(f"The host refused: {line or 'no answer'}", file=sys.stderr)
sys.exit(1)
PY
