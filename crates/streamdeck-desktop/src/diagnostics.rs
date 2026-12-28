//! Readiness checks a person can act on (host, GPU encoders, network, Tailscale, firewall, Steam) and a bounded,
//! sanitized tail of the host's log. Each check is a pure function of what was found, so it is tested without the
//! machine; the probing around them is short, time-limited and read-only. Nothing here reads `psk`, `devices.json`
//! or `web-clients`.

use crate::cmd;
use crate::net::LocalAddrs;
use crate::service::ServiceStatus;
use serde::Serialize;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// At most this much of the end of the log is read, however big the file.
pub const MAX_TAIL_BYTES: u64 = 256 * 1024;
/// Lines the log viewer may ask for.
pub const MAX_LOG_LINES: usize = 1000;
const MAX_LINE_CHARS: usize = 2000;
/// A run of this many hex digits or more is a key, token, hash or PSK, and is not shown.
const SECRET_HEX_RUN: usize = 32;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const ENCODERS: [(&str, &str); 3] = [
    ("vah265enc", "HEVC"),
    ("vah264enc", "H.264"),
    ("vaav1enc", "AV1"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub title: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    /// What to do about it.
    pub hint: Option<String>,
    /// A command to copy, where one helps.
    pub command: Option<String>,
}

impl Check {
    fn new(
        id: &'static str,
        title: &'static str,
        status: CheckStatus,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            id,
            title,
            status,
            detail: detail.into(),
            hint: None,
            command: None,
        }
    }

    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    fn command(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct DiagnosticsSummary {
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    pub info: usize,
}

pub fn summarize(checks: &[Check]) -> DiagnosticsSummary {
    let mut s = DiagnosticsSummary::default();
    for c in checks {
        match c.status {
            CheckStatus::Pass => s.pass += 1,
            CheckStatus::Warn => s.warn += 1,
            CheckStatus::Fail => s.fail += 1,
            CheckStatus::Info => s.info += 1,
        }
    }
    s
}

/// What the checks are about, gathered by the caller.
#[derive(Debug, Clone, Default)]
pub struct DiagInput {
    pub host_online: bool,
    pub host_version: Option<String>,
    pub host_error: Option<String>,
    pub service: ServiceStatus,
    #[cfg(unix)]
    pub web_port: u16,
    pub udp_port: u16,
    pub addrs: LocalAddrs,
}

#[cfg(unix)]
pub fn host_check(input: &DiagInput) -> Check {
    const T: &str = "StreamDeck host";
    let s = &input.service;
    if let Some(error) = &input.host_error {
        return Check::new("host", T, CheckStatus::Warn, error.clone())
            .hint("Update the host (scripts/host-install.sh), then restart it from the Overview.");
    }
    if input.host_online {
        let version = input.host_version.as_deref().unwrap_or("unknown version");
        let how = if s.running {
            "as a service"
        } else {
            "outside systemd"
        };
        let check = Check::new(
            "host",
            T,
            CheckStatus::Pass,
            format!("Running {how} (version {version})."),
        );
        return if s.installed && !s.autostart {
            check.hint("Turn on Start on Login so the host is ready whenever this PC is.")
        } else {
            check
        };
    }
    if !s.installed {
        return Check::new(
            "host",
            T,
            CheckStatus::Fail,
            "The host service is not installed.",
        )
        .hint("Run scripts/host-autostart.sh once from the StreamDeck folder.")
        .command("./scripts/host-autostart.sh");
    }
    if s.running {
        return Check::new(
            "host",
            T,
            CheckStatus::Warn,
            "The service is starting, or its control socket does not answer.",
        )
        .hint("Give it a few seconds; if it stays like this, restart the host.");
    }
    let state = if s.active_state.is_empty() {
        "stopped"
    } else {
        s.active_state.as_str()
    };
    Check::new(
        "host",
        T,
        CheckStatus::Fail,
        format!("The host is not running ({state})."),
    )
    .hint("Press Start on the Overview.")
}

/// `render_nodes`: the `/dev/dri/renderD*` found; `encoders`: each VA-API encoder and whether GStreamer has it
/// (`None`: `gst-inspect-1.0` could not be run).
#[cfg(unix)]
pub fn gpu_check(render_nodes: &[String], encoders: Option<&[(&str, bool)]>) -> Check {
    const T: &str = "GPU hardware encoding";
    if render_nodes.is_empty() {
        return Check::new(
            "gpu",
            T,
            CheckStatus::Fail,
            "No GPU render node (/dev/dri/renderD*) was found.",
        )
        .hint("Install the GPU's Mesa drivers and make sure this user may use the GPU.");
    }
    let Some(encoders) = encoders else {
        return Check::new(
            "gpu",
            T,
            CheckStatus::Warn,
            format!(
                "GPU found ({}), but gst-inspect-1.0 could not run.",
                render_nodes.join(", ")
            ),
        )
        .hint("Install GStreamer's tools and VA plugin (gst-plugins-bad).");
    };
    let names = |want: bool| -> Vec<&str> {
        encoders
            .iter()
            .filter(|(_, has)| *has == want)
            .filter_map(|(e, _)| ENCODERS.iter().find(|(n, _)| n == e).map(|(_, l)| *l))
            .collect()
    };
    let (have, missing) = (names(true), names(false));
    let hevc = encoders.iter().any(|(e, has)| *e == "vah265enc" && *has);
    let detail = if have.is_empty() {
        "No VA-API encoder is available to GStreamer.".to_string()
    } else {
        format!("Hardware encoders: {}.", have.join(", "))
    };
    let status = match (hevc, have.is_empty()) {
        (true, _) => CheckStatus::Pass,
        (false, false) => CheckStatus::Warn,
        (false, true) => CheckStatus::Fail,
    };
    let check = Check::new("gpu", T, status, detail);
    if status == CheckStatus::Pass && missing.is_empty() {
        check
    } else if status == CheckStatus::Pass {
        check.hint(format!("Not available: {} (optional).", missing.join(", ")))
    } else {
        check.hint("Install Mesa's VA-API driver and GStreamer's VA plugin (gst-plugins-bad), then restart the host.")
    }
}

/// The interface of the default IPv4 route (lowest metric) in `/proc/net/route`.
#[cfg(unix)]
pub fn parse_default_route(text: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(iface), Some(dest), Some(flags), Some(metric), Some(mask)) =
            (f.first(), f.get(1), f.get(3), f.get(6), f.get(7))
        else {
            continue;
        };
        let up = u32::from_str_radix(flags, 16).is_ok_and(|fl| fl & 1 != 0);
        let metric: u32 = metric.parse().unwrap_or(u32::MAX);
        if *dest == "00000000"
            && *mask == "00000000"
            && up
            && best.as_ref().is_none_or(|(m, _)| metric < *m)
        {
            best = Some((metric, (*iface).to_string()));
        }
    }
    best.map(|(_, iface)| iface)
}

#[cfg(unix)]
pub fn network_check(
    iface: Option<&str>,
    wireless: bool,
    lan: Option<std::net::Ipv4Addr>,
) -> Check {
    const T: &str = "Network connection";
    let Some(iface) = iface else {
        return Check::new(
            "network",
            T,
            CheckStatus::Fail,
            "No default network route: this PC looks offline.",
        )
        .hint("Connect this PC to your home network.");
    };
    let at = lan.map(|ip| format!(" at {ip}")).unwrap_or_default();
    if wireless {
        Check::new("network", T, CheckStatus::Warn, format!("Wi-Fi ({iface}){at}."))
            .hint("Wired Ethernet on the PC gives the smoothest stream; on Wi-Fi, prefer 5 or 6 GHz close to the router.")
    } else {
        Check::new(
            "network",
            T,
            CheckStatus::Pass,
            format!("Wired ({iface}){at}."),
        )
    }
}

pub fn tailscale_check(addrs: &LocalAddrs) -> Check {
    const T: &str = "Tailscale (away from home)";
    match addrs.tailscale_v4.first() {
        Some(ip) => Check::new(
            "tailscale",
            T,
            CheckStatus::Pass,
            format!("Connected as {ip}."),
        ),
        None => Check::new(
            "tailscale",
            T,
            CheckStatus::Info,
            "Not detected. Optional: it lets your Deck stream from anywhere.",
        )
        .hint("Install Tailscale on this PC and the Deck, signed in to the same account."),
    }
}

pub fn zerotier_check(addrs: &LocalAddrs) -> Check {
    const T: &str = "ZeroTier (away from home)";
    let ip = addrs
        .zerotier_v4
        .first()
        .map(|ip| ip.to_string())
        .or_else(|| addrs.zerotier_v6.first().map(|ip| ip.to_string()));
    match ip {
        Some(ip) => Check::new(
            "zerotier",
            T,
            CheckStatus::Pass,
            format!("Connected as {ip}."),
        ),
        None => Check::new(
            "zerotier",
            T,
            CheckStatus::Info,
            "Not detected. Optional: it lets your Deck stream from anywhere.",
        )
        .hint("Install ZeroTier on this PC and the Deck, joined to the same network."),
    }
}

pub fn vpn_check(addrs: &LocalAddrs, default_route_iface: Option<&str>) -> Option<Check> {
    let mut names = addrs.vpn_interfaces.clone();
    if let Some(iface) = default_route_iface
        && crate::net::is_vpn_iface(iface)
        && !names.iter().any(|n| n == iface)
    {
        names.push(iface.to_string());
    }
    if names.is_empty() {
        return None;
    }
    Some(
        Check::new(
            "vpn",
            "VPN tunnel active",
            CheckStatus::Warn,
            format!("Active VPN interface(s): {}.", names.join(", ")),
        )
        .hint(
            "Commercial VPNs (like Mullvad) can block home LAN discovery or add latency. \
             Enable 'Local network sharing' in your VPN app for home streaming, or use \
             Tailscale / ZeroTier for away-from-home play.",
        ),
    )
}

/// The firewall units of `units` that `systemctl is-active <units...>` (one state per line, in order) says are active.
#[cfg(unix)]
pub fn parse_is_active<'a>(units: &[&'a str], stdout: &str) -> Vec<&'a str> {
    units
        .iter()
        .zip(stdout.lines())
        .filter(|(_, state)| state.trim() == "active")
        .map(|(u, _)| *u)
        .collect()
}

#[cfg(unix)]
pub fn firewall_check(active: Option<&[&str]>, udp_port: u16, web_port: u16) -> Check {
    const T: &str = "Firewall ports";
    let ports = format!(
        "{udp_port}/udp (Deck), {web_port}/tcp (browser/TV), 47991-47995/udp (browser/TV media)"
    );
    let ufw = format!(
        "sudo ufw allow {udp_port}/udp && sudo ufw allow {web_port}/tcp && sudo ufw allow 47991:47995/udp"
    );
    let firewalld = format!(
        "sudo firewall-cmd --permanent --add-port={udp_port}/udp --add-port={web_port}/tcp --add-port=47991-47995/udp \
         && sudo firewall-cmd --reload"
    );
    match active {
        Some(active) if active.contains(&"firewalld.service") => Check::new(
            "firewall",
            T,
            CheckStatus::Warn,
            format!("firewalld is active. StreamDeck needs {ports}."),
        )
        .hint("Open the ports once:")
        .command(firewalld),
        Some(active) if !active.is_empty() => Check::new(
            "firewall",
            T,
            CheckStatus::Warn,
            format!("ufw is active. StreamDeck needs {ports}."),
        )
        .hint("Open the ports once:")
        .command(ufw),
        Some(_) => Check::new(
            "firewall",
            T,
            CheckStatus::Pass,
            format!("No ufw or firewalld running. StreamDeck uses {ports}."),
        ),
        None => Check::new(
            "firewall",
            T,
            CheckStatus::Info,
            format!("StreamDeck needs {ports}."),
        )
        .hint("If a firewall runs, open them, for example with ufw:")
        .command(ufw),
    }
}

/// Where Steam keeps its library under `home`, native or Flatpak.
#[cfg(unix)]
pub fn steam_check(home: &Path) -> Check {
    const T: &str = "Steam library";
    let candidates = [
        ".local/share/Steam",
        ".steam/steam",
        ".var/app/com.valvesoftware.Steam/.local/share/Steam",
    ];
    match candidates
        .iter()
        .map(|c| home.join(c))
        .find(|dir| dir.join("steamapps").is_dir())
    {
        Some(dir) => Check::new(
            "steam",
            T,
            CheckStatus::Pass,
            format!("Found at {}.", dir.display()),
        ),
        None => Check::new(
            "steam",
            T,
            CheckStatus::Info,
            "No Steam library found. The Deck's launcher will only offer the desktop.",
        )
        .hint("Install Steam on this PC to launch games from the Deck."),
    }
}

#[cfg(target_os = "linux")]
fn app_isolation_check(kwin: bool, pactl: bool, pw_dump: bool, overlay: bool) -> Check {
    const ID: &str = "app_isolation";
    const TITLE: &str = "Per-app video & audio isolation";
    let mut missing = Vec::new();
    let mut hints = Vec::new();
    if !kwin {
        missing.push("KWin D-Bus (org.kde.KWin)");
        hints.push("Run the host in a KDE Plasma session and check that busctl is installed.");
    }
    if !pactl {
        missing.push("pactl");
        hints.push("Install the PulseAudio utilities and check that pactl info works.");
    }
    if !pw_dump {
        missing.push("pw-dump");
        hints.push("Install the PipeWire tools.");
    }
    // Only the waiting screen uses textoverlay. Capture still works without it.
    let status = if missing.is_empty() {
        CheckStatus::Info
    } else {
        CheckStatus::Warn
    };
    if !overlay {
        missing.push("GStreamer textoverlay");
        hints.push("Install GStreamer tools and the Pango plugin for waiting screen text.");
    }
    if missing.is_empty() {
        Check::new(
            ID,
            TITLE,
            CheckStatus::Pass,
            "KWin D-Bus, pactl, pw-dump and GStreamer textoverlay are available.",
        )
    } else {
        Check::new(
            ID,
            TITLE,
            status,
            format!("Unavailable: {}.", missing.join(", ")),
        )
        .hint(hints.join(" "))
    }
}

#[cfg(target_os = "linux")]
fn probe_app_isolation() -> Check {
    use std::sync::Mutex;
    use std::time::Instant;

    // Snapshots arrive every 1.5 seconds. Reuse recent probes across the poller and diagnostics.
    static CACHE: Mutex<Option<(Instant, Check)>> = Mutex::new(None);
    if let Some((when, check)) = &*CACHE.lock().unwrap_or_else(|e| e.into_inner())
        && when.elapsed() < Duration::from_secs(15)
    {
        return check.clone();
    }

    let run = |program: &str, args: &[&str]| cmd::run(program, args, Duration::from_millis(500));
    let kwin = run(
        "busctl",
        &[
            "--user",
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            "s",
            "org.kde.KWin",
        ],
    )
    .is_ok_and(|out| out.success && out.stdout.trim() == "b true");
    let check = app_isolation_check(
        kwin,
        run("pactl", &["info"]).is_ok_and(|out| out.success),
        run("pw-dump", &["--version"]).is_ok_and(|out| out.success),
        run("gst-inspect-1.0", &["--exists", "textoverlay"]).is_ok_and(|out| out.success),
    );
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), check.clone()));
    check
}

#[cfg(unix)]
fn render_nodes() -> Vec<String> {
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .map(|dir| {
            dir.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("renderD"))
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes
}

#[cfg(unix)]
fn probe_encoders() -> Option<Vec<(&'static str, bool)>> {
    let mut found = Vec::new();
    for (name, _) in ENCODERS {
        match cmd::run("gst-inspect-1.0", &["--exists", name], PROBE_TIMEOUT) {
            Ok(out) => found.push((name, out.success)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                log::warn!("gst-inspect-1.0 {name}: {e}");
                found.push((name, false));
            }
        }
    }
    Some(found)
}

#[cfg(unix)]
fn default_route_is_wireless() -> (Option<String>, bool) {
    let iface = std::fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|t| parse_default_route(&t));
    let wireless = iface.as_ref().is_some_and(|i| {
        // An interface name from the kernel, checked anyway before it becomes part of a path.
        !i.contains('/')
            && i != ".."
            && Path::new("/sys/class/net")
                .join(i)
                .join("wireless")
                .exists()
    });
    (iface, wireless)
}

#[cfg(unix)]
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Checks for every refresh, including the cached Linux isolation probe.
#[cfg(unix)]
pub fn quick_checks(input: &DiagInput) -> Vec<Check> {
    let (iface, wireless) = default_route_is_wireless();
    let mut checks = vec![
        host_check(input),
        network_check(iface.as_deref(), wireless, input.addrs.lan_v4),
        tailscale_check(&input.addrs),
        zerotier_check(&input.addrs),
    ];
    if let Some(vpn) = vpn_check(&input.addrs, iface.as_deref()) {
        checks.push(vpn);
    }
    #[cfg(target_os = "linux")]
    checks.push(probe_app_isolation());
    checks.push(steam_check(&home_dir()));
    checks
}

/// Every check, the GPU probe and firewall look included; takes up to a few seconds.
#[cfg(unix)]
pub fn full_checks(input: &DiagInput) -> Vec<Check> {
    let mut checks = quick_checks(input);
    let encoders = probe_encoders();
    checks.insert(1, gpu_check(&render_nodes(), encoders.as_deref()));
    let units = ["ufw.service", "firewalld.service"];
    let active = cmd::run(
        "systemctl",
        &["is-active", units[0], units[1]],
        PROBE_TIMEOUT,
    )
    .ok()
    .map(|out| parse_is_active(&units, &out.stdout));
    let at = checks.len() - 1;
    checks.insert(
        at,
        firewall_check(active.as_deref(), input.udp_port, input.web_port),
    );
    checks
}

#[cfg(target_os = "windows")]
pub use windows::{full_checks, quick_checks};

#[cfg(any(target_os = "windows", test))]
fn parse_netsh_wlan_connected(text: &str, interface: Option<&str>) -> bool {
    let mut name = None;
    for (key, value) in text.lines().filter_map(|line| line.split_once(':')) {
        match key.trim() {
            key if key.eq_ignore_ascii_case("Name") => name = Some(value.trim()),
            key if key.eq_ignore_ascii_case("State")
                && value.trim().eq_ignore_ascii_case("connected")
                && interface
                    .is_none_or(|iface| name.is_some_and(|n| n.eq_ignore_ascii_case(iface))) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

#[cfg(target_os = "windows")]
mod windows {
    use super::*;
    use crate::service::{NOT_INSTALLED, configure_bundled_gstreamer, find_host_exe};
    use std::process::Command;

    const ENCODERS: [(&str, &str); 11] = [
        ("amfh265enc", "HEVC"),
        ("nvh265enc", "HEVC"),
        ("qsvh265enc", "HEVC"),
        ("mfh265enc", "HEVC"),
        ("amfh264enc", "H.264"),
        ("nvh264enc", "H.264"),
        ("qsvh264enc", "H.264"),
        ("mfh264enc", "H.264"),
        ("amfav1enc", "AV1"),
        ("nvav1enc", "AV1"),
        ("qsvav1enc", "AV1"),
    ];

    fn host_check(input: &DiagInput) -> Check {
        const T: &str = "StreamDeck host";
        let s = &input.service;
        if let Some(error) = &input.host_error {
            return Check::new("host", T, CheckStatus::Warn, error.clone())
                .hint("Update the host with the StreamDeck Windows Installer, then restart it from Overview.");
        }
        if input.host_online {
            let version = input.host_version.as_deref().unwrap_or("unknown version");
            let check = Check::new(
                "host",
                T,
                CheckStatus::Pass,
                format!("Running (version {version})."),
            );
            return if s.installed && !s.autostart {
                check.hint("Turn on Start on Login to start the host when you sign in.")
            } else {
                check
            };
        }
        if !s.installed {
            return Check::new("host", T, CheckStatus::Fail, NOT_INSTALLED);
        }
        if s.running {
            return Check::new(
                "host",
                T,
                CheckStatus::Warn,
                "The host is starting or its control interface is unavailable.",
            )
            .hint("Give it a few seconds. If this continues, restart the host from Overview.");
        }
        Check::new("host", T, CheckStatus::Fail, "The host is stopped.")
            .hint("Press Start on Overview.")
    }

    fn gpu_check() -> Check {
        const T: &str = "GPU hardware encoding";
        const INSPECT: &str = "gst-inspect-1.0.exe";
        let bundled = [find_host_exe(), std::env::current_exe().ok()]
            .into_iter()
            .flatten()
            .map(|exe| exe.with_file_name(INSPECT))
            .find(|exe| exe.is_file());
        let mut codecs = Vec::new();
        for (encoder, codec) in ENCODERS {
            let mut command =
                Command::new(bundled.as_deref().unwrap_or_else(|| Path::new(INSPECT)));
            command.args(["--exists", encoder]);
            if let Some(dir) = bundled.as_deref().and_then(Path::parent)
                && let Err(e) = configure_bundled_gstreamer(&mut command, dir)
            {
                return Check::new(
                    "gpu",
                    T,
                    CheckStatus::Warn,
                    format!("Could not set up bundled GStreamer: {e:#}"),
                );
            }
            match cmd::run_command(command, PROBE_TIMEOUT) {
                Ok(out) if out.success && !codecs.contains(&codec) => codecs.push(codec),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Check::new("gpu", T, CheckStatus::Info, "GStreamer hardware encoding could not be checked because gst-inspect-1.0.exe is missing.")
                        .hint("Install the StreamDeck Windows bundle or add the GStreamer tools to PATH.");
                }
                Err(e) => {
                    return Check::new(
                        "gpu",
                        T,
                        CheckStatus::Warn,
                        format!("gst-inspect-1.0.exe could not check hardware encoders: {e}"),
                    );
                }
            }
        }
        if codecs.is_empty() {
            return Check::new(
                "gpu",
                T,
                CheckStatus::Warn,
                "No Windows hardware encoder was found.",
            )
            .hint("Update your GPU drivers and check the StreamDeck GStreamer installation.");
        }
        let status = if codecs.contains(&"HEVC") {
            CheckStatus::Pass
        } else {
            CheckStatus::Warn
        };
        Check::new(
            "gpu",
            T,
            status,
            format!("Hardware encoders: {}.", codecs.join(", ")),
        )
    }

    fn network_check(addrs: &LocalAddrs) -> Check {
        const T: &str = "Network connection";
        let address = addrs
            .lan_v4
            .map(|ip| ip.to_string())
            .or_else(|| addrs.global_v6.first().map(|ip| ip.to_string()));
        let Some(address) = address else {
            return Check::new(
                "network",
                T,
                CheckStatus::Fail,
                "No LAN or global IPv6 address was found.",
            )
            .hint("Connect this PC to your home network.");
        };
        let iface = addrs.lan_interface.as_deref();
        let wireless = cmd::run("netsh.exe", &["wlan", "show", "interfaces"], PROBE_TIMEOUT)
            .is_ok_and(|out| out.success && parse_netsh_wlan_connected(&out.stdout, iface));
        let location = iface.map_or_else(|| address.clone(), |name| format!("{name} at {address}"));
        if wireless {
            Check::new("network", T, CheckStatus::Warn, format!("Wi-Fi ({location})."))
                .hint("Wired Ethernet on the PC gives the smoothest stream; on Wi-Fi, prefer 5 or 6 GHz close to the router.")
        } else {
            Check::new(
                "network",
                T,
                CheckStatus::Pass,
                format!("Connected ({location})."),
            )
        }
    }

    fn firewall_check(udp_port: u16) -> Check {
        const T: &str = "Firewall ports";
        const RULES: [&str; 2] = ["StreamDeck Native (UDP 47998)", "StreamDeck Host"];
        let mut last_err = None;
        for rule_name in RULES {
            let arg = format!("name={rule_name}");
            let rule = cmd::run(
                "netsh.exe",
                &["advfirewall", "firewall", "show", "rule", &arg],
                PROBE_TIMEOUT,
            );
            match rule {
                Ok(out)
                    if out.success
                        && out.stdout.lines().any(|line| {
                            line.split_once(':').is_some_and(|(_, name)| {
                                name.trim().eq_ignore_ascii_case(rule_name)
                            })
                        }) =>
                {
                    return Check::new(
                        "firewall",
                        T,
                        CheckStatus::Pass,
                        format!("Found the {rule_name} firewall rule."),
                    );
                }
                Ok(_) => {}
                Err(e) => last_err = Some(e),
            }
        }
        let udp_port = if udp_port == 0 {
            crate::model::DEFAULT_UDP_PORT
        } else {
            udp_port
        };
        let detail = match last_err {
            Some(e) => format!("Could not query Windows Firewall: {e}"),
            None => "No StreamDeck Host firewall rule was found.".into(),
        };
        Check::new("firewall", T, CheckStatus::Warn, detail)
            .hint("Allow inbound Deck streaming in an administrator PowerShell window.")
            .command(format!(
                r#"New-NetFirewallRule -DisplayName "StreamDeck Host" -Direction Inbound -Protocol UDP -LocalPort {udp_port} -Action Allow"#
            ))
    }

    fn steam_check() -> Check {
        const T: &str = "Steam library";
        let registry_path = cmd::run(
            "reg.exe",
            &["query", r"HKCU\Software\Valve\Steam", "/v", "SteamPath"],
            PROBE_TIMEOUT,
        )
        .ok()
        .filter(|out| out.success)
        .and_then(|out| {
            out.stdout.lines().find_map(|line| {
                let (name, path) = line.split_once("REG_SZ")?;
                (name.trim().eq_ignore_ascii_case("SteamPath") && !path.trim().is_empty())
                    .then(|| PathBuf::from(path.trim()))
            })
        });
        let found = registry_path
            .into_iter()
            .chain([r"C:\Program Files (x86)\Steam", r"C:\Program Files\Steam"].map(PathBuf::from))
            .find(|dir| dir.join("steamapps").is_dir());
        match found {
            Some(dir) => Check::new(
                "steam",
                T,
                CheckStatus::Pass,
                format!("Found at {}.", dir.display()),
            ),
            None => Check::new(
                "steam",
                T,
                CheckStatus::Info,
                "No Steam library found. The Deck's launcher will only offer the desktop.",
            )
            .hint("Install Steam on this PC to launch games from the Deck."),
        }
    }

    fn vigem_check() -> Check {
        const T: &str = "Virtual Xbox 360 controller";
        if find_host_exe().is_some_and(|exe| exe.with_file_name("ViGEmClient.dll").is_file()) {
            return Check::new(
                "vigem",
                T,
                CheckStatus::Pass,
                "Found ViGEmClient.dll alongside streamdeck-host.exe.",
            );
        }
        Check::new("vigem", T, CheckStatus::Info, "ViGEmClient.dll was not found alongside streamdeck-host.exe.")
            .hint("For optional virtual Xbox 360 controller hosting, install ViGEmBus and place ViGEmClient.dll beside the host.")
    }

    pub fn quick_checks(input: &DiagInput) -> Vec<Check> {
        let mut checks = vec![
            host_check(input),
            network_check(&input.addrs),
            tailscale_check(&input.addrs),
            zerotier_check(&input.addrs),
        ];
        if let Some(vpn) = vpn_check(&input.addrs, None) {
            checks.push(vpn);
        }
        checks.push(steam_check());
        checks.push(vigem_check());
        checks
    }

    pub fn full_checks(input: &DiagInput) -> Vec<Check> {
        let mut checks = quick_checks(input);
        checks.insert(1, gpu_check());
        let fw_pos = checks
            .iter()
            .position(|c| c.id == "steam")
            .unwrap_or(checks.len());
        checks.insert(fw_pos, firewall_check(input.udp_port));
        checks
    }
}

/// The host log path, using XDG_STATE_HOME, LOCALAPPDATA or HOME in that order.
pub fn host_log_path() -> Option<PathBuf> {
    let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    non_empty("XDG_STATE_HOME")
        .or_else(|| non_empty("LOCALAPPDATA"))
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|state| state.join("streamdeck").join("host.log"))
}

/// A log line fit to show: terminal escape sequences and control characters removed, secret-looking hex runs
/// replaced, and long lines cut.
pub fn sanitize_log_line(line: &str) -> String {
    let mut clean = String::with_capacity(line.len().min(MAX_LINE_CHARS));
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // ESC [ params final: a colour or cursor sequence, dropped whole.
            if chars.peek() == Some(&'[') {
                chars.next();
                for p in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&p) {
                        break;
                    }
                }
            }
        } else if c == '\t' {
            clean.push(' ');
        } else if !c.is_control()
            && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            clean.push(c);
        }
    }
    let redacted = redact_hex_runs(&clean);
    if redacted.chars().count() > MAX_LINE_CHARS {
        let mut cut: String = redacted.chars().take(MAX_LINE_CHARS).collect();
        cut.push('…');
        cut
    } else {
        redacted
    }
}

fn redact_hex_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.len() >= SECRET_HEX_RUN {
            out.push_str("[redacted]");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_hexdigit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The last `max_lines` lines of the log at `path` (at most `MAX_LOG_LINES`), sanitized; only the final
/// `MAX_TAIL_BYTES` of the file are read. A missing log gives no lines.
pub fn read_recent_logs_from(path: &Path, max_lines: usize) -> std::io::Result<Vec<String>> {
    let max_lines = max_lines.clamp(1, MAX_LOG_LINES);
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.take(MAX_TAIL_BYTES).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    // Reading from the middle of the file starts in the middle of a line: that piece is not shown.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let skip = lines.len().saturating_sub(max_lines);
    Ok(lines
        .into_iter()
        .skip(skip)
        .map(sanitize_log_line)
        .collect())
}

/// The host log's last `max_lines` lines.
pub fn read_recent_logs(max_lines: usize) -> Vec<String> {
    let Some(path) = host_log_path() else {
        return Vec::new();
    };
    match read_recent_logs_from(&path, max_lines) {
        Ok(lines) => lines,
        Err(e) => vec![format!("Could not read {}: {e}", path.display())],
    }
}

/// Builds a sanitized, shareable plain-text diagnostics report (no PSKs, device keys, or tokens).
pub fn build_report(
    host_name: &str,
    host_online: bool,
    version: Option<&str>,
    checks: &[Check],
    logs: &[String],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "StreamDeck Diagnostics Report\nHost: {} ({}, version {})\n\nChecks:\n",
        sanitize_log_line(host_name),
        if host_online { "online" } else { "offline" },
        sanitize_log_line(version.unwrap_or("unknown"))
    ));
    for c in checks {
        let status = match c.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
            CheckStatus::Info => "INFO",
        };
        out.push_str(&format!("- [{status}] {}: {}\n", c.title, sanitize_log_line(&c.detail)));
        if let Some(hint) = &c.hint {
            out.push_str(&format!("  Hint: {}\n", sanitize_log_line(hint)));
        }
    }
    out.push_str("\nRecent host log (redacted):\n");
    if logs.is_empty() {
        out.push_str("(no log lines)\n");
    } else {
        for line in logs {
            out.push_str(&sanitize_log_line(line));
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offline::tests::temp_dir;

    #[cfg(target_os = "linux")]
    #[test]
    fn app_isolation_reports_ready_or_optional_waiting_text() {
        let ready = app_isolation_check(true, true, true, true);
        assert_eq!(ready.id, "app_isolation");
        assert_eq!(ready.title, "Per-app video & audio isolation");
        assert_eq!(ready.status, CheckStatus::Pass);
        assert!(ready.hint.is_none());

        let no_text = app_isolation_check(true, true, true, false);
        assert_eq!(no_text.status, CheckStatus::Info);
        assert_eq!(no_text.detail, "Unavailable: GStreamer textoverlay.");
        assert!(no_text.hint.unwrap().contains("Pango"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn app_isolation_warns_about_missing_video_and_audio_tools() {
        let check = app_isolation_check(false, false, false, true);
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(
            check.detail,
            "Unavailable: KWin D-Bus (org.kde.KWin), pactl, pw-dump."
        );
        let hint = check.hint.unwrap();
        for fix in ["KDE Plasma", "PulseAudio", "PipeWire"] {
            assert!(hint.contains(fix), "{hint}");
        }
    }

    #[test]
    fn recognizes_connected_windows_wlan_interfaces() {
        let output = "There are 2 interfaces on the system:\r\n\r\n\
                      Name : Wi-Fi\r\nDescription : Adapter\r\nState : disconnected\r\n\
                      Name : Wi-Fi 2\r\nState : connected\r\nSSID : Home\r\n";
        assert!(parse_netsh_wlan_connected(output, None));
        assert!(parse_netsh_wlan_connected(output, Some("wi-fi 2")));
        assert!(!parse_netsh_wlan_connected(output, Some("Wi-Fi")));
        assert!(!parse_netsh_wlan_connected(output, Some("Ethernet")));
        assert!(!parse_netsh_wlan_connected(
            "Hosted network status: connected",
            None
        ));
        assert!(!parse_netsh_wlan_connected(
            "There is no wireless interface on the system.",
            None
        ));
    }

    #[test]
    #[cfg(unix)]
    fn host_check_says_what_to_do() {
        let installed_stopped = ServiceStatus {
            systemd_available: true,
            installed: true,
            active_state: "inactive".into(),
            ..Default::default()
        };
        let c = host_check(&DiagInput {
            service: installed_stopped.clone(),
            ..Default::default()
        });
        assert_eq!(c.status, CheckStatus::Fail);
        assert!(c.detail.contains("inactive") && c.hint.unwrap().contains("Start"));
        let c = host_check(&DiagInput::default());
        assert_eq!(
            (c.status, c.command.as_deref()),
            (CheckStatus::Fail, Some("./scripts/host-autostart.sh"))
        );
        let running = ServiceStatus {
            running: true,
            autostart: true,
            ..installed_stopped.clone()
        };
        let c = host_check(&DiagInput {
            host_online: true,
            host_version: Some("0.1.0".into()),
            service: running.clone(),
            ..Default::default()
        });
        assert_eq!(
            (c.status, c.detail.as_str(), c.hint),
            (
                CheckStatus::Pass,
                "Running as a service (version 0.1.0).",
                None
            )
        );
        let c = host_check(&DiagInput {
            host_online: false,
            service: running,
            ..Default::default()
        });
        assert_eq!(c.status, CheckStatus::Warn);
        let c = host_check(&DiagInput {
            host_online: true,
            host_error: Some("old host".into()),
            ..Default::default()
        });
        assert_eq!(
            (c.status, c.detail.as_str()),
            (CheckStatus::Warn, "old host")
        );
    }

    #[test]
    #[cfg(unix)]
    fn gpu_check_wants_hevc() {
        let nodes = ["renderD128".to_string()];
        assert_eq!(gpu_check(&[], None).status, CheckStatus::Fail);
        assert_eq!(gpu_check(&nodes, None).status, CheckStatus::Warn);
        let all = [("vah265enc", true), ("vah264enc", true), ("vaav1enc", true)];
        let c = gpu_check(&nodes, Some(&all));
        assert_eq!(
            (c.status, c.detail.as_str(), c.hint),
            (
                CheckStatus::Pass,
                "Hardware encoders: HEVC, H.264, AV1.",
                None
            )
        );
        let c = gpu_check(
            &nodes,
            Some(&[
                ("vah265enc", true),
                ("vah264enc", true),
                ("vaav1enc", false),
            ]),
        );
        assert_eq!(c.status, CheckStatus::Pass);
        assert_eq!(c.hint.as_deref(), Some("Not available: AV1 (optional)."));
        assert_eq!(
            gpu_check(
                &nodes,
                Some(&[
                    ("vah265enc", false),
                    ("vah264enc", true),
                    ("vaav1enc", false)
                ])
            )
            .status,
            CheckStatus::Warn
        );
        assert_eq!(
            gpu_check(
                &nodes,
                Some(&[
                    ("vah265enc", false),
                    ("vah264enc", false),
                    ("vaav1enc", false)
                ])
            )
            .status,
            CheckStatus::Fail
        );
    }

    #[test]
    #[cfg(unix)]
    fn finds_the_default_route_and_its_kind() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     wlan0\t00000000\t0105A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                     eth0\t00000000\t0105A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                     eth1\t00000000\t0105A8C0\t0002\t0\t0\t10\t00000000\t0\t0\t0\n\
                     wlan0\t0005A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(
            parse_default_route(table).as_deref(),
            Some("eth0"),
            "lowest metric among routes that are up"
        );
        assert_eq!(parse_default_route("Iface\tDestination\n"), None);
        assert_eq!(parse_default_route(""), None);
        assert_eq!(parse_default_route("header\nshort line\n"), None);
        assert_eq!(
            network_check(Some("eth0"), false, None).status,
            CheckStatus::Pass
        );
        let wifi = network_check(Some("wlan0"), true, Some("192.168.5.13".parse().unwrap()));
        assert_eq!(
            (wifi.status, wifi.detail.as_str()),
            (CheckStatus::Warn, "Wi-Fi (wlan0) at 192.168.5.13.")
        );
        assert_eq!(network_check(None, false, None).status, CheckStatus::Fail);
    }

    #[test]
    #[cfg(unix)]
    fn tailscale_firewall_and_steam_checks() {
        let mut addrs = LocalAddrs::default();
        assert_eq!(tailscale_check(&addrs).status, CheckStatus::Info);
        addrs.tailscale_v4.push("100.101.102.103".parse().unwrap());
        assert_eq!(
            tailscale_check(&addrs).detail,
            "Connected as 100.101.102.103."
        );

        let mut zt = LocalAddrs::default();
        let absent = zerotier_check(&zt);
        assert_eq!(absent.id, "zerotier");
        assert_eq!(absent.title, "ZeroTier (away from home)");
        assert_eq!(absent.status, CheckStatus::Info);
        assert_eq!(
            absent.detail,
            "Not detected. Optional: it lets your Deck stream from anywhere."
        );
        assert_eq!(
            absent.hint.as_deref(),
            Some("Install ZeroTier on this PC and the Deck, joined to the same network.")
        );
        zt.zerotier_v6.push("fc12:3456::1".parse().unwrap());
        let v6_only = zerotier_check(&zt);
        assert_eq!(v6_only.status, CheckStatus::Pass);
        assert_eq!(v6_only.detail, "Connected as fc12:3456::1.");
        zt.zerotier_v4.push("10.147.20.5".parse().unwrap());
        let with_v4 = zerotier_check(&zt);
        assert_eq!(with_v4.status, CheckStatus::Pass);
        assert_eq!(with_v4.detail, "Connected as 10.147.20.5.");
        assert!(vpn_check(&zt, Some("wlan0")).is_none());
        let vpn = vpn_check(&zt, Some("wg0-mullvad")).expect("VPN check expected");
        assert_eq!((vpn.id, vpn.status), ("vpn", CheckStatus::Warn));
        assert!(vpn.detail.contains("wg0-mullvad"));
        let key = "ab".repeat(32);
        let report = build_report(
            "Gaming PC",
            true,
            Some("0.1.0"),
            &[vpn],
            &[format!("paired with {key}")],
        );
        assert!(report.contains("Gaming PC") && report.contains("[WARN] VPN tunnel active"));
        assert!(!report.contains(&key) && report.contains("[redacted]"));

        let units = ["ufw.service", "firewalld.service"];
        assert_eq!(
            parse_is_active(&units, "inactive\nactive\n"),
            ["firewalld.service"]
        );
        assert_eq!(
            parse_is_active(&units, "active\ninactive\n"),
            ["ufw.service"]
        );
        assert!(parse_is_active(&units, "").is_empty());
        let ufw = firewall_check(Some(&["ufw.service"]), 47998, 48000);
        assert_eq!(ufw.status, CheckStatus::Warn);
        assert_eq!(
            ufw.command.as_deref(),
            Some(
                "sudo ufw allow 47998/udp && sudo ufw allow 48000/tcp && sudo ufw allow 47991:47995/udp"
            )
        );
        assert!(
            firewall_check(Some(&["firewalld.service"]), 47998, 47990)
                .command
                .unwrap()
                .starts_with("sudo firewall-cmd")
        );
        assert_eq!(
            firewall_check(Some(&[]), 47998, 47990).status,
            CheckStatus::Pass
        );
        assert_eq!(firewall_check(None, 47998, 47990).status, CheckStatus::Info);

        let home = temp_dir("steam");
        assert_eq!(steam_check(&home).status, CheckStatus::Info);
        std::fs::create_dir_all(home.join(".steam/steam/steamapps")).unwrap();
        assert_eq!(steam_check(&home).status, CheckStatus::Pass);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn summarizes_by_status() {
        let checks = [
            Check::new("a", "A", CheckStatus::Pass, ""),
            Check::new("b", "B", CheckStatus::Warn, ""),
            Check::new("c", "C", CheckStatus::Pass, ""),
            Check::new("d", "D", CheckStatus::Info, ""),
        ];
        assert_eq!(
            summarize(&checks),
            DiagnosticsSummary {
                pass: 2,
                warn: 1,
                fail: 0,
                info: 1
            }
        );
    }

    #[test]
    fn log_lines_are_sanitized() {
        assert_eq!(
            sanitize_log_line("\u{1b}[31mERROR\u{1b}[0m bad\tthing\u{7}\r"),
            "ERROR bad thing"
        );
        assert_eq!(sanitize_log_line("rtl \u{202e}txet\u{2066}"), "rtl txet");
        let key = "ab".repeat(32);
        assert_eq!(
            sanitize_log_line(&format!("paired with key {key}.")),
            "paired with key [redacted]."
        );
        assert_eq!(
            sanitize_log_line("device 0123456789abcdef seen"),
            "device 0123456789abcdef seen",
            "ids stay"
        );
        assert_eq!(sanitize_log_line("Grüße ✓"), "Grüße ✓");
        let long = sanitize_log_line(&"x".repeat(5000));
        assert_eq!(long.chars().count(), MAX_LINE_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn log_tail_is_bounded_and_drops_a_partial_first_line() {
        let dir = temp_dir("logs");
        let path = dir.join("host.log");
        assert_eq!(
            read_recent_logs_from(&path, 10).unwrap(),
            Vec::<String>::new(),
            "no log yet"
        );
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        assert_eq!(read_recent_logs_from(&path, 2).unwrap(), ["two", "three"]);
        assert_eq!(
            read_recent_logs_from(&path, 0).unwrap(),
            ["three"],
            "at least one line"
        );
        assert_eq!(
            read_recent_logs_from(&path, 100).unwrap(),
            ["one", "two", "three"]
        );

        // A log much bigger than the tail: only its end is read, starting at a whole line.
        let mut big = String::new();
        let mut n = 0;
        while (big.len() as u64) < 3 * MAX_TAIL_BYTES {
            big.push_str(&format!(
                "[2026-12-20T04:00:00Z INFO streamdeck_host] line {n:06} padding padding padding\n"
            ));
            n += 1;
        }
        std::fs::write(&path, &big).unwrap();
        let tail = read_recent_logs_from(&path, MAX_LOG_LINES + 500).unwrap();
        assert_eq!(tail.len(), MAX_LOG_LINES, "capped");
        assert!(tail.last().unwrap().contains(&format!("line {:06}", n - 1)));
        assert!(
            tail.iter().all(|l| l.starts_with("[2026")),
            "no partial line"
        );
        let all_in_tail = read_recent_logs_from(&path, MAX_LOG_LINES).unwrap();
        let bytes: usize = all_in_tail.iter().map(|l| l.len() + 1).sum();
        assert!(bytes as u64 <= MAX_TAIL_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
