//! Update checks and access to `host.conf`, `devices.json` and `web-clients` while the host is offline.
//! The files live in `~/.config/streamdeck` and follow `streamdeck-host` (its `config.rs`, `devices.rs` and
//! `web/auth.rs`): the same keys, defaults and bounds, whole-file atomic `0600` writes, and lines or fields this app
//! does not know are kept.
//!
//! A device's `key` in `devices.json` is never read into anything here: the file is edited as JSON, and the list the
//! app shows is made of the visible fields only.

use crate::model::{
    BrowserDeviceView, ConfigPatch, HostConfigView, NativeDeviceView, UpdateStatusView,
};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use streamdeck_proto::updater::{self, ReleaseInfo, SemVer};

pub const RELEASES_URL: &str = "https://github.com/gleebly/StreamDeck/releases/latest";

pub fn check_update() -> UpdateStatusView {
    release_status(updater::fetch_latest_release(None))
}

fn release_status(release: Result<ReleaseInfo>) -> UpdateStatusView {
    let current_version = env!("CARGO_PKG_VERSION");
    let mut status = UpdateStatusView {
        current_version: current_version.into(),
        source: Some("github".into()),
        release_url: Some(RELEASES_URL.into()),
        last_checked_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs()),
        ..UpdateStatusView::default()
    };
    let (release, current) = match release.and_then(|release| {
        let current = SemVer::parse(current_version)?;
        Ok((release, current))
    }) {
        Ok(versions) => versions,
        Err(error) => {
            log::warn!("Could not check for updates while the host is offline: {error:#}");
            status.state = "error".into();
            status.error = Some(
                "Could not check for updates. Check your internet connection and try again.".into(),
            );
            return status;
        }
    };
    status.update_available = release.version.is_newer_than(&current);
    status.state = if status.update_available {
        "available".into()
    } else {
        "up_to_date".into()
    };
    status.latest_version = Some(release.version.to_string());
    status.release_notes = release.body;
    if let Some(url) = release.html_url {
        status.release_url = Some(url);
    }
    status
}

pub const DEFAULT_VIRTUAL_SIZE: (u32, u32) = (1280, 800);
const VIRTUAL_WIDTHS: std::ops::RangeInclusive<u32> = 640..=3840;
const VIRTUAL_HEIGHTS: std::ops::RangeInclusive<u32> = 360..=2160;
pub const DEFAULT_WEB_PORT: u16 = 47990;
const WEB_PORTS: std::ops::RangeInclusive<u16> = 1024..=65535;
const CODECS: [&str; 4] = ["hevc10", "hevc", "av1", "h264"];
const DEFAULT_MAX_BITRATE_KBPS: u32 = 120_000;
const DEFAULT_MIN_BITRATE_KBPS: u32 = 2_500;
const MAX_BITRATES: std::ops::RangeInclusive<u32> = 5_000..=250_000;
const MIN_BITRATES: std::ops::RangeInclusive<u32> = 1_000..=50_000;
const MAX_NAME_CHARS: usize = 48;
const MAX_MONITOR_CHARS: usize = 64;
/// The host's files are small; anything bigger than this is not one of them.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Where the host keeps its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFiles {
    pub dir: PathBuf,
}

impl ConfigFiles {
    /// `$XDG_CONFIG_HOME/streamdeck`, else `$HOME/.config/streamdeck`, as the host.
    pub fn from_env() -> Self {
        let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        let base = non_empty("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                non_empty("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".config")
            });
        Self {
            dir: base.join("streamdeck"),
        }
    }

    pub fn host_conf(&self) -> PathBuf {
        self.dir.join("host.conf")
    }

    pub fn devices_json(&self) -> PathBuf {
        self.dir.join("devices.json")
    }

    pub fn web_clients(&self) -> PathBuf {
        self.dir.join("web-clients")
    }
}

impl Default for HostConfigView {
    fn default() -> Self {
        Self {
            web_enabled: true,
            virtual_display: true,
            virtual_size: DEFAULT_VIRTUAL_SIZE,
            host_name: None,
            web_port: DEFAULT_WEB_PORT,
            monitor: None,
            codec: "hevc10".into(),
            max_bitrate_kbps: DEFAULT_MAX_BITRATE_KBPS,
            min_bitrate_kbps: DEFAULT_MIN_BITRATE_KBPS,
            audio_enabled: true,
            input_enabled: true,
            discoverable: true,
            auto_update: false,
        }
    }
}

/// Writes `path` whole or not at all: a private (0600) temporary file next to it, synced, then renamed over it.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    use std::fs::File;
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::{self, Write};
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn rename_replace(tmp: &Path, path: &Path) -> io::Result<()> {
        let renamed = std::fs::rename(tmp, path);
        #[cfg(target_os = "windows")]
        if let Err(e) = &renamed
            && matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
            )
            && path.is_file()
        {
            std::fs::remove_file(path)?;
            return std::fs::rename(tmp, path);
        }
        renamed
    }

    let write = || -> io::Result<()> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut dirs = DirBuilder::new();
        dirs.recursive(true);
        #[cfg(unix)]
        dirs.mode(0o700);
        dirs.create(parent)?;

        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let (tmp, mut file) = loop {
            let mut tmp_name = name.to_os_string();
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            tmp_name.push(format!(".tmp-{}-{id}", std::process::id()));
            let tmp = parent.join(tmp_name);
            match opts.open(&tmp) {
                Ok(file) => break (tmp, file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        };

        let written = (|| {
            #[cfg(unix)]
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(bytes)?;
            file.sync_all()
        })();
        drop(file);
        if let Err(err) = written.and_then(|()| rename_replace(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        #[cfg(unix)]
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
        Ok(())
    };
    write().with_context(|| format!("writing {}", path.display()))
}

/// The file's text; `None` when it does not exist.
fn read_small(path: &Path) -> Result<Option<String>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!(
            "{} is larger than {} KiB; it is not one of StreamDeck's files",
            path.display(),
            MAX_FILE_BYTES / 1024
        );
    }
    String::from_utf8(bytes)
        .map(Some)
        .with_context(|| format!("{} is not text", path.display()))
}

// ---- host.conf ----

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn valid_size((w, h): (u32, u32)) -> bool {
    VIRTUAL_WIDTHS.contains(&w) && VIRTUAL_HEIGHTS.contains(&h)
}

fn parse_size(value: &str) -> Option<(u32, u32)> {
    let (w, h) = value
        .trim()
        .to_ascii_lowercase()
        .split_once('x')
        .map(|(w, h)| (w.trim().parse(), h.trim().parse()))?;
    let (w, h) = (w.ok()?, h.ok()?);
    valid_size((w, h)).then_some((w, h))
}

/// Empty means the system's host name (`None`), else 1-48 characters without control characters.
pub fn valid_host_name(value: &str) -> Result<Option<String>, &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if value.chars().count() > MAX_NAME_CHARS || value.chars().any(char::is_control) {
        return Err("host_name has to be 1 to 48 characters, without control characters");
    }
    Ok(Some(value.to_string()))
}

/// Empty or `auto` means KWin's main monitor (`None`), else an output name of 1-64 of `A-Za-z0-9._-`.
pub fn valid_monitor(value: &str) -> Result<Option<String>, &'static str> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    let fine = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    if value.len() > MAX_MONITOR_CHARS || !value.bytes().all(fine) {
        return Err(
            "monitor has to be an output name such as DP-2 (1 to 64 of A-Z a-z 0-9 . _ -), or auto",
        );
    }
    Ok(Some(value.to_string()))
}

pub fn valid_codec(value: &str) -> Result<String, &'static str> {
    let value = value.trim().to_ascii_lowercase();
    if CODECS.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err("codec has to be hevc10, hevc, av1 or h264")
    }
}

fn parse_number<T: std::str::FromStr + PartialOrd>(
    value: &str,
    range: &std::ops::RangeInclusive<T>,
) -> Option<T> {
    value.trim().parse().ok().filter(|v| range.contains(v))
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

const KNOWN_KEYS: [&str; 13] = [
    "web",
    "virtual_display",
    "virtual_size",
    "host_name",
    "web_port",
    "monitor",
    "codec",
    "max_bitrate_kbps",
    "min_bitrate_kbps",
    "audio",
    "input",
    "discoverable",
    "auto_update",
];

/// The settings `text` gives, as the host reads them: a line that makes no sense keeps the default.
pub fn parse_host_conf(text: &str) -> HostConfigView {
    let mut c = HostConfigView::default();
    for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
        match key.trim() {
            "web" => c.web_enabled = parse_bool(value).unwrap_or(c.web_enabled),
            "virtual_display" => c.virtual_display = parse_bool(value).unwrap_or(c.virtual_display),
            "virtual_size" => c.virtual_size = parse_size(value).unwrap_or(c.virtual_size),
            "host_name" => c.host_name = valid_host_name(value).unwrap_or(c.host_name),
            "web_port" => c.web_port = parse_number(value, &WEB_PORTS).unwrap_or(c.web_port),
            "monitor" => c.monitor = valid_monitor(value).unwrap_or(c.monitor),
            "codec" => c.codec = valid_codec(value).unwrap_or(c.codec),
            "max_bitrate_kbps" => {
                c.max_bitrate_kbps =
                    parse_number(value, &MAX_BITRATES).unwrap_or(c.max_bitrate_kbps)
            }
            "min_bitrate_kbps" => {
                c.min_bitrate_kbps =
                    parse_number(value, &MIN_BITRATES).unwrap_or(c.min_bitrate_kbps)
            }
            "audio" => c.audio_enabled = parse_bool(value).unwrap_or(c.audio_enabled),
            "input" => c.input_enabled = parse_bool(value).unwrap_or(c.input_enabled),
            "discoverable" => c.discoverable = parse_bool(value).unwrap_or(c.discoverable),
            "auto_update" => c.auto_update = parse_bool(value).unwrap_or(c.auto_update),
            _ => {}
        }
    }
    if c.min_bitrate_kbps > c.max_bitrate_kbps {
        c.min_bitrate_kbps = DEFAULT_MIN_BITRATE_KBPS;
    }
    c
}

/// `config` with `patch` applied, or why not; every field is checked before any is taken (the host's `with_patch`).
pub fn apply_patch(config: &HostConfigView, patch: &ConfigPatch) -> Result<HostConfigView, String> {
    let mut next = config.clone();
    if let Some(v) = patch.web_enabled {
        next.web_enabled = v;
    }
    if let Some(v) = patch.virtual_display {
        next.virtual_display = v;
    }
    if let Some(size) = patch.virtual_size {
        if !valid_size(size) {
            return Err("virtual_size has to be [640-3840, 360-2160]".into());
        }
        next.virtual_size = size;
    }
    if let Some(name) = &patch.host_name {
        next.host_name = valid_host_name(name)?;
    }
    if let Some(port) = patch.web_port {
        if !WEB_PORTS.contains(&port) {
            return Err("web_port has to be 1024 to 65535".into());
        }
        next.web_port = port;
    }
    if let Some(monitor) = &patch.monitor {
        next.monitor = valid_monitor(monitor)?;
    }
    if let Some(codec) = &patch.codec {
        next.codec = valid_codec(codec)?;
    }
    if let Some(kbps) = patch.max_bitrate_kbps {
        if !MAX_BITRATES.contains(&kbps) {
            return Err("max_bitrate_kbps has to be 5000 to 250000".into());
        }
        next.max_bitrate_kbps = kbps;
    }
    if let Some(kbps) = patch.min_bitrate_kbps {
        if !MIN_BITRATES.contains(&kbps) {
            return Err("min_bitrate_kbps has to be 1000 to 50000".into());
        }
        next.min_bitrate_kbps = kbps;
    }
    if next.min_bitrate_kbps > next.max_bitrate_kbps {
        return Err("min_bitrate_kbps must not exceed max_bitrate_kbps".into());
    }
    if let Some(v) = patch.audio_enabled {
        next.audio_enabled = v;
    }
    if let Some(v) = patch.input_enabled {
        next.input_enabled = v;
    }
    if let Some(v) = patch.discoverable {
        next.discoverable = v;
    }
    if let Some(v) = patch.auto_update {
        next.auto_update = v;
    }
    Ok(next)
}

/// The file the host would write for `c` (`HostConfig::to_text`), then every line of `previous` that is not one of
/// the host's keys, as it was.
pub fn render_host_conf(c: &HostConfigView, previous: &str) -> String {
    let (w, h) = c.virtual_size;
    let mut text = format!(
        "web={}\nvirtual_display={}\nvirtual_size={w}x{h}\n",
        on_off(c.web_enabled),
        on_off(c.virtual_display)
    );
    let d = HostConfigView::default();
    let mut extra = |differs: bool, line: String| {
        if differs {
            text.push_str(&line);
            text.push('\n');
        }
    };
    extra(
        c.host_name != d.host_name,
        format!("host_name={}", c.host_name.as_deref().unwrap_or("")),
    );
    extra(c.web_port != d.web_port, format!("web_port={}", c.web_port));
    extra(
        c.monitor != d.monitor,
        format!("monitor={}", c.monitor.as_deref().unwrap_or("auto")),
    );
    extra(c.codec != d.codec, format!("codec={}", c.codec));
    extra(
        c.max_bitrate_kbps != d.max_bitrate_kbps,
        format!("max_bitrate_kbps={}", c.max_bitrate_kbps),
    );
    extra(
        c.min_bitrate_kbps != d.min_bitrate_kbps,
        format!("min_bitrate_kbps={}", c.min_bitrate_kbps),
    );
    extra(
        c.audio_enabled != d.audio_enabled,
        format!("audio={}", on_off(c.audio_enabled)),
    );
    extra(
        c.input_enabled != d.input_enabled,
        format!("input={}", on_off(c.input_enabled)),
    );
    extra(
        c.discoverable != d.discoverable,
        format!("discoverable={}", on_off(c.discoverable)),
    );
    extra(
        c.auto_update != d.auto_update,
        format!("auto_update={}", on_off(c.auto_update)),
    );
    for line in previous.lines() {
        let known = line
            .split_once('=')
            .is_some_and(|(key, _)| KNOWN_KEYS.contains(&key.trim()));
        if !known && !line.trim().is_empty() {
            text.push_str(line);
            text.push('\n');
        }
    }
    text
}

/// The saved settings; defaults for a missing file.
pub fn read_host_conf(path: &Path) -> Result<HostConfigView> {
    Ok(read_small(path)?
        .map(|t| parse_host_conf(&t))
        .unwrap_or_default())
}

/// Checks `patch` whole, then writes the new settings; nothing changes when it is bad.
pub fn update_host_conf(path: &Path, patch: &ConfigPatch) -> Result<HostConfigView> {
    let previous = read_small(path)?.unwrap_or_default();
    let next = apply_patch(&parse_host_conf(&previous), patch).map_err(anyhow::Error::msg)?;
    write_private_atomic(path, render_host_conf(&next, &previous).as_bytes())?;
    log::info!(
        "Saved host settings to {} (the host is not running)",
        path.display()
    );
    Ok(next)
}

// ---- devices.json ----

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A device or browser name as given, trimmed: 1 to 48 characters with no control characters.
pub fn valid_device_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        bail!("a name has to be 1 to {MAX_NAME_CHARS} characters, without control characters");
    }
    Ok(name.to_string())
}

/// `devices.json` as JSON, checked to be the host's format; `None` when there is none.
fn read_device_file(path: &Path) -> Result<Option<serde_json::Value>> {
    let Some(text) = read_small(path)? else {
        return Ok(None);
    };
    let damaged = || {
        format!(
            "{} is damaged; start the host once to set it aside",
            path.display()
        )
    };
    let value: serde_json::Value = serde_json::from_str(&text).with_context(damaged)?;
    if !value
        .get("devices")
        .is_some_and(serde_json::Value::is_array)
    {
        bail!("{}", damaged());
    }
    Ok(Some(value))
}

/// The visible fields of a stored device the host would accept; its key is looked at (to skip what the host skips),
/// never kept.
fn visible_device(entry: &serde_json::Value) -> Option<NativeDeviceView> {
    let key_ok = entry
        .get("key")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|k| is_lower_hex(k, 64));
    let id = entry.get("id")?.as_str()?;
    let name = entry.get("name")?.as_str()?;
    if !key_ok || !is_lower_hex(id, 16) || valid_device_name(name).ok().as_deref() != Some(name) {
        return None;
    }
    let num = |k: &str| {
        entry
            .get(k)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    Some(NativeDeviceView {
        id: id.to_string(),
        name: name.to_string(),
        kind: entry
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("other")
            .to_string(),
        paired_at: num("paired_at"),
        last_seen_at: num("last_seen_at"),
        last_addr: entry
            .get("last_addr")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        connected: false,
    })
}

pub fn list_native(path: &Path) -> Result<Vec<NativeDeviceView>> {
    let Some(file) = read_device_file(path)? else {
        return Ok(Vec::new());
    };
    let entries = file
        .get("devices")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut seen = Vec::<NativeDeviceView>::new();
    for device in entries.iter().filter_map(visible_device) {
        if !seen.iter().any(|d| d.id == device.id) {
            seen.push(device);
        }
    }
    Ok(seen)
}

/// Changes the one device `id` names (`Some` replaces it, `None` drops it) and writes the file; false when no device
/// has that id. Fields this app does not know, keys among them, are written back as they were.
fn edit_native(
    path: &Path,
    id: &str,
    change: impl Fn(&mut serde_json::Value) -> bool,
) -> Result<bool> {
    if !is_lower_hex(id, 16) {
        bail!("not a device id: {id:?}");
    }
    let Some(mut file) = read_device_file(path)? else {
        return Ok(false);
    };
    let Some(devices) = file
        .get_mut("devices")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Ok(false);
    };
    let Some(index) = devices
        .iter()
        .position(|d| d.get("id").and_then(serde_json::Value::as_str) == Some(id))
    else {
        return Ok(false);
    };
    let keep = devices.get_mut(index).is_some_and(change);
    if !keep {
        devices.remove(index);
    }
    let text = serde_json::to_string_pretty(&file).context("encoding the paired devices")?;
    write_private_atomic(path, text.as_bytes())?;
    Ok(true)
}

pub fn rename_native(path: &Path, id: &str, name: &str) -> Result<bool> {
    let name = valid_device_name(name)?;
    edit_native(path, id, |device| {
        if let Some(map) = device.as_object_mut() {
            map.insert("name".into(), serde_json::Value::String(name.clone()));
        }
        true
    })
}

pub fn remove_native(path: &Path, id: &str) -> Result<bool> {
    edit_native(path, id, |_| false)
}

// ---- web-clients ----

/// One line of `web-clients`: `<hash> <paired at> <name>`, the hash 64 hex characters. The hash stays here.
fn parse_client_line(line: &str) -> Option<(String, BrowserDeviceView)> {
    let mut parts = line.trim().splitn(3, ' ');
    let hash = parts
        .next()
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let paired_at = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    let name = parts
        .next()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("browser");
    let hash = hash.to_ascii_lowercase();
    let id = hash.get(..16)?.to_string();
    Some((
        hash,
        BrowserDeviceView {
            id,
            name: name.to_string(),
            paired_at,
            connected: false,
        },
    ))
}

/// `id_or_hash` names the browser: its whole hash or its 16-character id, nothing shorter.
fn names_client(hash: &str, id_or_hash: &str) -> bool {
    let wanted = id_or_hash.trim().to_ascii_lowercase();
    match wanted.len() {
        64 => wanted == hash,
        16 => hash.starts_with(&wanted),
        _ => false,
    }
}

/// A name as safe to write into a file of one browser per line (the host's `clean_name`).
pub fn clean_browser_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " ._-()".contains(*c))
        .take(48)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "browser".to_string()
    } else {
        cleaned.to_string()
    }
}

pub fn list_browsers(path: &Path) -> Result<Vec<BrowserDeviceView>> {
    Ok(read_small(path)?
        .map(|text| {
            text.lines()
                .filter_map(parse_client_line)
                .map(|(_, device)| device)
                .collect()
        })
        .unwrap_or_default())
}

fn rewrite_browsers(
    path: &Path,
    id_or_hash: &str,
    change: impl Fn(&str, u64) -> Option<String>,
) -> Result<bool> {
    let Some(text) = read_small(path)? else {
        return Ok(false);
    };
    let named =
        |line: &str| parse_client_line(line).filter(|(hash, _)| names_client(hash, id_or_hash));
    match text.lines().filter(|line| named(line).is_some()).count() {
        0 => return Ok(false),
        1 => {}
        _ => bail!("more than one paired browser has the id {id_or_hash}"),
    }
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let replacement = match named(line) {
            Some((hash, device)) => change(&hash, device.paired_at),
            None => Some(line.to_string()),
        };
        if let Some(line) = replacement {
            out.push_str(&line);
            out.push('\n');
        }
    }
    write_private_atomic(path, out.as_bytes())?;
    Ok(true)
}

pub fn rename_browser(path: &Path, id_or_hash: &str, name: &str) -> Result<bool> {
    let name = clean_browser_name(&valid_device_name(name)?);
    rewrite_browsers(path, id_or_hash, |hash, paired_at| {
        Some(format!("{hash} {paired_at} {name}"))
    })
}

pub fn remove_browser(path: &Path, id_or_hash: &str) -> Result<bool> {
    rewrite_browsers(path, id_or_hash, |_, _| None)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("streamdeck-desktop-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    pub(crate) const KEY_A: &str =
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1";
    pub(crate) const KEY_B: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb2";
    pub(crate) const HASH_1: &str =
        "1111111111111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    pub(crate) const HASH_2: &str =
        "2222222222222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    pub(crate) fn devices_json() -> String {
        serde_json::json!({
            "version": 1,
            "devices": [
                {"id":"0123456789abcdef","name":"Living room Deck","kind":"steam_deck","key":KEY_A,
                 "paired_at":100,"last_seen_at":200,"last_addr":"192.168.5.20:47998","future_field":7},
                {"id":"fedcba9876543210","name":"Laptop","kind":"desktop","key":KEY_B,"paired_at":300,"last_seen_at":400},
                {"id":"BAD","name":"bad","kind":"other","key":KEY_A,"paired_at":1,"last_seen_at":1},
                {"id":"1111222233334444","name":"no key","kind":"other","paired_at":1,"last_seen_at":1}
            ]
        })
        .to_string()
    }

    #[test]
    fn host_conf_reads_like_the_host() {
        assert_eq!(parse_host_conf(""), HostConfigView::default());
        let c = parse_host_conf(
            "web=off\nvirtual_display = true\nvirtual_size=1920X1080\nhost_name= Gaming PC \nweb_port=48000\n\
             monitor=DP-2\ncodec=AV1\nmax_bitrate_kbps=80000\nmin_bitrate_kbps=4000\naudio=off\ninput=0\ndiscoverable=false\n",
        );
        assert!(!c.web_enabled && c.virtual_display);
        assert_eq!(c.virtual_size, (1920, 1080));
        assert_eq!(
            (c.host_name.as_deref(), c.web_port, c.monitor.as_deref()),
            (Some("Gaming PC"), 48000, Some("DP-2"))
        );
        assert_eq!(
            (c.codec.as_str(), c.max_bitrate_kbps, c.min_bitrate_kbps),
            ("av1", 80_000, 4_000)
        );
        assert!(!c.audio_enabled && !c.input_enabled && !c.discoverable);
        for junk in [
            "web_port=80",
            "monitor=../../etc",
            "codec=vp9",
            "virtual_size=1x1",
            "max_bitrate_kbps=1",
            "web=maybe",
        ] {
            assert_eq!(parse_host_conf(junk), HostConfigView::default(), "{junk}");
        }
        let floor = parse_host_conf("max_bitrate_kbps=6000\nmin_bitrate_kbps=40000\n");
        assert_eq!(
            floor.min_bitrate_kbps, DEFAULT_MIN_BITRATE_KBPS,
            "a floor above the ceiling goes back"
        );
    }

    #[test]
    fn auto_update_patches_round_trip_and_omit_the_default() {
        let dir = temp_dir("conf-auto-update");
        let path = dir.join("host.conf");
        let legacy = "web=on\nvirtual_display=off\nvirtual_size=1920x1080\n";
        std::fs::write(&path, legacy).unwrap();
        assert!(!read_host_conf(&path).unwrap().auto_update);
        assert!(!parse_host_conf("auto_update=on\nauto_update=off\n").auto_update);

        for (enabled, expected) in [
            (true, format!("{legacy}auto_update=on\n")),
            (false, legacy.into()),
        ] {
            let patch = ConfigPatch {
                auto_update: Some(enabled),
                ..ConfigPatch::default()
            };
            assert_eq!(
                update_host_conf(&path, &patch).unwrap().auto_update,
                enabled
            );
            assert_eq!(read_host_conf(&path).unwrap().auto_update, enabled);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_release_status_compares_versions_and_includes_release_details() {
        let current = SemVer::parse(env!("CARGO_PKG_VERSION")).unwrap();
        let newer = format!("{}.0.0", current.major + 1);
        for (version, available, state) in [
            (newer, true, "available"),
            (current.to_string(), false, "up_to_date"),
        ] {
            let json = serde_json::json!({
                "tag_name": format!("v{version}"),
                "body": "Improved streaming",
                "html_url": "https://example.org/release",
                "assets": [],
            });
            let status = release_status(updater::parse_github_release_json(&json.to_string()));
            assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
            assert_eq!(status.latest_version.as_deref(), Some(version.as_str()));
            assert_eq!(status.update_available, available);
            assert_eq!(status.state, state);
            assert_eq!(status.source.as_deref(), Some("github"));
            assert_eq!(status.release_notes.as_deref(), Some("Improved streaming"));
            assert_eq!(
                status.release_url.as_deref(),
                Some("https://example.org/release")
            );
            assert!(!status.ota_client_ready);
            assert_eq!(status.error, None);
            assert!(status.last_checked_unix > 0);
        }
    }

    #[test]
    fn offline_release_failure_becomes_a_friendly_status() {
        let status = release_status(Err(anyhow::anyhow!("network unreachable")));
        assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(status.latest_version, None);
        assert!(!status.update_available);
        assert_eq!(status.state, "error");
        assert_eq!(status.release_url.as_deref(), Some(RELEASES_URL));
        assert!(
            status
                .error
                .unwrap()
                .contains("Check your internet connection")
        );
    }

    #[test]
    fn host_conf_patches_are_checked_whole_and_keep_unknown_lines() {
        let dir = temp_dir("conf");
        let path = dir.join("host.conf");
        std::fs::write(
            &path,
            "# my notes\nweb=on\nfuture_key=42\nvirtual_display=off\n",
        )
        .unwrap();
        let patch = ConfigPatch {
            web_port: Some(48001),
            host_name: Some(" Den ".into()),
            ..ConfigPatch::default()
        };
        let next = update_host_conf(&path, &patch).unwrap();
        assert_eq!(
            (
                next.web_port,
                next.host_name.as_deref(),
                next.virtual_display
            ),
            (48001, Some("Den"), false)
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "web=on\nvirtual_display=off\nvirtual_size=1280x800\nhost_name=Den\nweb_port=48001\n# my notes\nfuture_key=42\n"
        );
        assert_eq!(mode(&path), 0o600);
        assert!(!dir.join("host.conf.tmp").exists());
        let before = std::fs::read_to_string(&path).unwrap();
        for bad in [
            ConfigPatch {
                web_port: Some(80),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                codec: Some("vp9".into()),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                monitor: Some("DP 1".into()),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                host_name: Some("a\nb".into()),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                host_name: Some("n".repeat(49)),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                virtual_size: Some((100, 100)),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                min_bitrate_kbps: Some(45_000),
                max_bitrate_kbps: Some(40_000),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                web_port: Some(48002),
                max_bitrate_kbps: Some(1),
                ..ConfigPatch::default()
            },
        ] {
            assert!(update_host_conf(&path, &bad).is_err(), "{bad:?}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                before,
                "nothing changes: {bad:?}"
            );
        }
        // Back to the defaults: their lines go, and empty/auto clear.
        let back = ConfigPatch {
            web_port: Some(DEFAULT_WEB_PORT),
            host_name: Some(String::new()),
            monitor: Some("auto".into()),
            virtual_display: Some(true),
            ..ConfigPatch::default()
        };
        update_host_conf(&path, &back).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "web=on\nvirtual_display=on\nvirtual_size=1280x800\n# my notes\nfuture_key=42\n"
        );
        // A missing file is the defaults, and a first change makes it.
        let fresh = dir.join("sub").join("host.conf");
        assert_eq!(read_host_conf(&fresh).unwrap(), HostConfigView::default());
        update_host_conf(
            &fresh,
            &ConfigPatch {
                codec: Some("H264".into()),
                ..ConfigPatch::default()
            },
        )
        .unwrap();
        assert_eq!(read_host_conf(&fresh).unwrap().codec, "h264");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn devices_list_without_keys_and_skip_what_the_host_skips() {
        let dir = temp_dir("devices-list");
        let path = dir.join("devices.json");
        assert_eq!(list_native(&path).unwrap(), [], "no file, no devices");
        std::fs::write(&path, devices_json()).unwrap();
        let list = list_native(&path).unwrap();
        let names: Vec<_> = list.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Living room Deck", "Laptop"]);
        assert_eq!(list[0].last_addr.as_deref(), Some("192.168.5.20:47998"));
        assert_eq!(
            (
                list[0].paired_at,
                list[0].last_seen_at,
                list[0].kind.as_str()
            ),
            (100, 200, "steam_deck")
        );
        let shown = serde_json::to_string(&list).unwrap();
        assert!(
            !shown.contains(KEY_A) && !shown.contains(KEY_B) && !shown.contains("\"key\""),
            "{shown}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn devices_rename_and_remove_keep_keys_and_unknown_fields() {
        let dir = temp_dir("devices-edit");
        let path = dir.join("devices.json");
        std::fs::write(&path, devices_json()).unwrap();
        assert!(rename_native(&path, "0123456789abcdef", "  Bedroom Deck ").unwrap());
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file["devices"][0]["name"], "Bedroom Deck");
        assert_eq!(
            file["devices"][0]["key"], KEY_A,
            "the key is written back as it was"
        );
        assert_eq!(file["devices"][0]["future_field"], 7);
        assert_eq!(file["version"], 1);
        assert_eq!(mode(&path), 0o600);

        assert!(
            !rename_native(&path, "aaaaaaaaaaaaaaaa", "Nobody").unwrap(),
            "no such device"
        );
        for bad_name in ["", "   ", "a\u{7}b", &"n".repeat(49)] {
            assert!(
                rename_native(&path, "0123456789abcdef", bad_name).is_err(),
                "{bad_name:?}"
            );
        }
        for bad_id in [
            "",
            "0123",
            "0123456789ABCDEF",
            "../../etc/passwd",
            "0123456789abcdeg",
        ] {
            assert!(remove_native(&path, bad_id).is_err(), "{bad_id:?}");
        }
        assert!(remove_native(&path, "fedcba9876543210").unwrap());
        assert!(
            !remove_native(&path, "fedcba9876543210").unwrap(),
            "already gone"
        );
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let ids: Vec<_> = file["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["0123456789abcdef", "BAD", "1111222233334444"],
            "entries the app does not show stay"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_devices_file_is_refused_not_rewritten() {
        let dir = temp_dir("devices-damaged");
        let path = dir.join("devices.json");
        for damaged in ["{not json", "[]", r#"{"version":1}"#, r#"{"devices":"x"}"#] {
            std::fs::write(&path, damaged).unwrap();
            assert!(list_native(&path).is_err(), "{damaged}");
            assert!(
                rename_native(&path, "0123456789abcdef", "x").is_err(),
                "{damaged}"
            );
            assert!(
                remove_native(&path, "0123456789abcdef").is_err(),
                "{damaged}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                damaged,
                "left as it was"
            );
        }
        std::fs::write(&path, vec![b' '; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        assert!(
            list_native(&path).is_err(),
            "an oversized file is not read whole"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browsers_list_rename_and_remove_like_the_host() {
        let dir = temp_dir("browsers");
        let path = dir.join("web-clients");
        assert_eq!(list_browsers(&path).unwrap(), []);
        assert!(
            !remove_browser(&path, &HASH_1[..16]).unwrap(),
            "no file, nothing to remove"
        );
        std::fs::write(
            &path,
            format!("{HASH_1} 1700000000 Living room TV\n# a note\n{HASH_2}\nnot a line\n"),
        )
        .unwrap();
        let list = list_browsers(&path).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            (
                list[0].id.as_str(),
                list[0].name.as_str(),
                list[0].paired_at
            ),
            (&HASH_1[..16], "Living room TV", 1_700_000_000)
        );
        assert_eq!((list[1].name.as_str(), list[1].paired_at), ("browser", 0));
        assert!(
            !serde_json::to_string(&list).unwrap().contains(HASH_1),
            "the hash is not shown"
        );

        assert!(rename_browser(&path, &HASH_1[..16], "Kitchen <TV>; rm").unwrap());
        assert!(
            rename_browser(&path, HASH_2, "Phone").unwrap(),
            "the whole hash names it too"
        );
        assert!(
            rename_browser(&path, &HASH_1[..8], "x").is_ok_and(|r| !r),
            "a short prefix names nothing"
        );
        assert!(rename_browser(&path, &HASH_1[..16], "\u{7}").is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{HASH_1} 1700000000 Kitchen TV rm\n# a note\n{HASH_2} 0 Phone\nnot a line\n"),
            "other lines are kept as they were"
        );
        assert_eq!(mode(&path), 0o600);
        assert!(remove_browser(&path, &HASH_2[..16]).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{HASH_1} 1700000000 Kitchen TV rm\n# a note\nnot a line\n")
        );

        let twin = format!("{}{}", &HASH_1[..16], "c".repeat(48));
        std::fs::write(&path, format!("{HASH_1} 1 A\n{twin} 2 B\n")).unwrap();
        assert!(
            remove_browser(&path, &HASH_1[..16]).is_err(),
            "an id two browsers share names neither"
        );
        assert!(remove_browser(&path, &twin).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_writes_are_private_and_leave_no_temporary_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = temp_dir("atomic");
        let nested = dir.join("nested");
        let path = nested.join("file");
        write_private_atomic(&path, b"initial").unwrap();
        assert_eq!(
            std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let other = dir.join("other");
        std::fs::write(&other, b"untouched").unwrap();
        let stale = nested.join("file.tmp");
        symlink(&other, &stale).unwrap();
        let payloads: Vec<_> = (0..8).map(|byte| vec![byte; 4096]).collect();
        let barrier = std::sync::Barrier::new(payloads.len());
        std::thread::scope(|scope| {
            for payload in &payloads {
                let (path, barrier) = (&path, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    write_private_atomic(path, payload).unwrap();
                });
            }
        });
        assert!(payloads.contains(&std::fs::read(&path).unwrap()));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&other).unwrap(), b"untouched");
        assert_eq!(std::fs::read_link(&stale).unwrap(), other);
        assert!(write_private_atomic(&nested, b"cannot replace directory").is_err());
        assert_eq!(std::fs::read_dir(&nested).unwrap().count(), 2);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
