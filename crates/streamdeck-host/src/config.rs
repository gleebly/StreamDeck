//! Host settings kept across restarts: `~/.config/streamdeck/host.conf`, one `key=value` per line.
//!
//! `web=on|off` serves the browser client or not. `virtual_display=on|off` is monitors-off streaming (on unless
//! turned off): with every monitor switched off, the Deck gets a KWin virtual output of `virtual_size=WxH` pixels
//! (default 1280x800, the Deck's screen) instead. The command line still wins for the run it starts (`--no-web`).
//!
//! Further keys, each written only when it differs from its default (so a file from before them reads and writes the
//! same): `host_name=` (1-48 characters; empty means the system's host name), `web_port=` (1024-65535, default 47990),
//! `monitor=` (an output name such as `DP-2`; empty or `auto` means KWin's main monitor), `codec=hevc10|hevc|av1|h264`,
//! `max_bitrate_kbps=` (5000-250000, default 120000), `min_bitrate_kbps=` (1000-50000, default 2500; above the
//! maximum it falls back to 2500), `audio=on|off`, `input=on|off`, `discoverable=on|off` (all on by default),
//! and `auto_update=on|off` (off by default). A line
//! that makes no sense keeps the default, as before. Command-line flags still win for the run they start.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HostConfig {
    pub web_enabled: bool,
    pub virtual_display: bool,
    /// Width and height of the virtual display in pixels (`[w, h]` in JSON).
    pub virtual_size: (u32, u32),
    /// The name the host goes by; `None`: the system's host name.
    pub host_name: Option<String>,
    pub web_port: u16,
    /// The monitor the Deck sees when it is on; `None`: KWin's main one.
    pub monitor: Option<String>,
    /// `hevc10`, `hevc`, `av1` or `h264`.
    pub codec: String,
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub audio_enabled: bool,
    pub input_enabled: bool,
    pub discoverable: bool,
    #[serde(default)]
    pub auto_update: bool,
    #[serde(skip)]
    file: Option<PathBuf>,
}

/// The Steam Deck's own screen.
pub const DEFAULT_VIRTUAL_SIZE: (u32, u32) = (1280, 800);
const VIRTUAL_WIDTHS: std::ops::RangeInclusive<u32> = 640..=3840;
const VIRTUAL_HEIGHTS: std::ops::RangeInclusive<u32> = 360..=2160;
pub const DEFAULT_WEB_PORT: u16 = 47990;
const WEB_PORTS: std::ops::RangeInclusive<u16> = 1024..=65535;
pub const CODECS: [&str; 4] = ["hevc10", "hevc", "av1", "h264"];
pub const DEFAULT_CODEC: &str = "hevc10";
pub const DEFAULT_MAX_BITRATE_KBPS: u32 = 120_000;
pub const DEFAULT_MIN_BITRATE_KBPS: u32 = 2_500;
const MAX_BITRATES: std::ops::RangeInclusive<u32> = 5_000..=250_000;
const MIN_BITRATES: std::ops::RangeInclusive<u32> = 1_000..=50_000;
const MAX_HOST_NAME_CHARS: usize = 48;
const MAX_MONITOR_CHARS: usize = 64;

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            web_enabled: true,
            virtual_display: true,
            virtual_size: DEFAULT_VIRTUAL_SIZE,
            host_name: None,
            web_port: DEFAULT_WEB_PORT,
            monitor: None,
            codec: DEFAULT_CODEC.to_string(),
            max_bitrate_kbps: DEFAULT_MAX_BITRATE_KBPS,
            min_bitrate_kbps: DEFAULT_MIN_BITRATE_KBPS,
            audio_enabled: true,
            input_enabled: true,
            discoverable: true,
            auto_update: false,
            file: None,
        }
    }
}

/// The per-user host settings file.
pub fn default_path() -> Option<PathBuf> {
    let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    #[cfg(target_os = "windows")]
    let base = non_empty("APPDATA")
        .map(PathBuf::from)
        .or_else(|| non_empty("USERPROFILE").map(|home| Path::new(&home).join(".config")));
    #[cfg(not(target_os = "windows"))]
    let base = non_empty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| Path::new(&home).join(".config")));
    base.map(|dir| dir.join("streamdeck").join("host.conf"))
}

pub(crate) fn system_host_name() -> String {
    #[cfg(target_os = "windows")]
    {
        let name: String = std::env::var("COMPUTERNAME")
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_HOST_NAME_CHARS)
            .collect();
        let name = name.trim();
        if name.is_empty() { "This PC".into() } else { name.into() }
    }
    #[cfg(not(target_os = "windows"))]
    crate::steam::read_hostname()
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// `WxH`, each within what a virtual display may be.
fn parse_size(value: &str) -> Option<(u32, u32)> {
    let (w, h) = value.trim().to_ascii_lowercase().split_once('x').map(|(w, h)| (w.trim().parse(), h.trim().parse()))?;
    let (w, h) = (w.ok()?, h.ok()?);
    valid_size((w, h)).then_some((w, h))
}

fn valid_size((w, h): (u32, u32)) -> bool {
    VIRTUAL_WIDTHS.contains(&w) && VIRTUAL_HEIGHTS.contains(&h)
}

/// A host name: empty means the system's (`None`), else 1-48 characters without control characters.
pub fn valid_host_name(value: &str) -> Result<Option<String>, &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if value.chars().count() > MAX_HOST_NAME_CHARS || value.chars().any(char::is_control) {
        return Err("host_name has to be 1 to 48 characters, without control characters");
    }
    Ok(Some(value.to_string()))
}

/// A monitor: empty or `auto` means KWin's main one (`None`), else an output name of 1-64 of `A-Za-z0-9._-`.
pub fn valid_monitor(value: &str) -> Result<Option<String>, &'static str> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    let fine = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    if value.len() > MAX_MONITOR_CHARS || !value.bytes().all(fine) {
        return Err("monitor has to be an output name such as DP-2 (1 to 64 of A-Z a-z 0-9 . _ -), or auto");
    }
    Ok(Some(value.to_string()))
}

/// One of `CODECS`, in any case.
pub fn valid_codec(value: &str) -> Result<String, &'static str> {
    let value = value.trim().to_ascii_lowercase();
    if CODECS.contains(&value.as_str()) { Ok(value) } else { Err("codec has to be hevc10, hevc, av1 or h264") }
}

fn parse_number<T: std::str::FromStr + PartialOrd>(value: &str, range: &std::ops::RangeInclusive<T>) -> Option<T> {
    value.trim().parse().ok().filter(|v| range.contains(v))
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

impl HostConfig {
    /// The saved settings, or the defaults where the file is missing, unreadable or a line makes no sense.
    pub fn load() -> Self {
        match default_path() {
            Some(file) => Self::load_from(file),
            None => Self::default(),
        }
    }

    pub fn load_from(file: PathBuf) -> Self {
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                log::warn!("Could not read {}: {e}; using default host settings", file.display());
                String::new()
            }
        };
        Self { file: Some(file), ..Self::parse(&text) }
    }

    fn parse(text: &str) -> Self {
        let mut config = Self::default();
        for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
            match key.trim() {
                "web" => config.web_enabled = parse_bool(value).unwrap_or(config.web_enabled),
                "virtual_display" => config.virtual_display = parse_bool(value).unwrap_or(config.virtual_display),
                "virtual_size" => config.virtual_size = parse_size(value).unwrap_or(config.virtual_size),
                "host_name" => config.host_name = valid_host_name(value).unwrap_or(config.host_name),
                "web_port" => config.web_port = parse_number(value, &WEB_PORTS).unwrap_or(config.web_port),
                "monitor" => config.monitor = valid_monitor(value).unwrap_or(config.monitor),
                "codec" => config.codec = valid_codec(value).unwrap_or(config.codec),
                "max_bitrate_kbps" => {
                    config.max_bitrate_kbps = parse_number(value, &MAX_BITRATES).unwrap_or(config.max_bitrate_kbps)
                }
                "min_bitrate_kbps" => {
                    config.min_bitrate_kbps = parse_number(value, &MIN_BITRATES).unwrap_or(config.min_bitrate_kbps)
                }
                "audio" => config.audio_enabled = parse_bool(value).unwrap_or(config.audio_enabled),
                "input" => config.input_enabled = parse_bool(value).unwrap_or(config.input_enabled),
                "discoverable" => config.discoverable = parse_bool(value).unwrap_or(config.discoverable),
                "auto_update" => config.auto_update = parse_bool(value).unwrap_or(config.auto_update),
                _ => {}
            }
        }
        // Each bound is fine on its own, but a floor above the ceiling is not: the floor goes back to its default,
        // which is below every allowed ceiling.
        if config.min_bitrate_kbps > config.max_bitrate_kbps {
            config.min_bitrate_kbps = DEFAULT_MIN_BITRATE_KBPS;
        }
        config
    }

    fn to_text(&self) -> String {
        let (w, h) = self.virtual_size;
        let (web, virt) = (on_off(self.web_enabled), on_off(self.virtual_display));
        let mut text = format!("web={web}\nvirtual_display={virt}\nvirtual_size={w}x{h}\n");
        let defaults = Self::default();
        let mut extra = |differs: bool, line: String| {
            if differs {
                text.push_str(&line);
                text.push('\n');
            }
        };
        extra(self.host_name != defaults.host_name, format!("host_name={}", self.host_name.as_deref().unwrap_or("")));
        extra(self.web_port != defaults.web_port, format!("web_port={}", self.web_port));
        extra(self.monitor != defaults.monitor, format!("monitor={}", self.monitor.as_deref().unwrap_or("auto")));
        extra(self.codec != defaults.codec, format!("codec={}", self.codec));
        extra(self.max_bitrate_kbps != defaults.max_bitrate_kbps, format!("max_bitrate_kbps={}", self.max_bitrate_kbps));
        extra(self.min_bitrate_kbps != defaults.min_bitrate_kbps, format!("min_bitrate_kbps={}", self.min_bitrate_kbps));
        extra(self.audio_enabled != defaults.audio_enabled, format!("audio={}", on_off(self.audio_enabled)));
        extra(self.input_enabled != defaults.input_enabled, format!("input={}", on_off(self.input_enabled)));
        extra(self.discoverable != defaults.discoverable, format!("discoverable={}", on_off(self.discoverable)));
        if self.auto_update != defaults.auto_update {
            text.push_str("auto_update=on\n");
        }
        text
    }

    /// The host name set here, else the system's.
    pub fn effective_host_name(&self) -> String {
        self.host_name.clone().unwrap_or_else(system_host_name)
    }

    /// These settings with `patch` applied, or why not: every field is checked before any is taken, so a patch with
    /// one bad value changes nothing.
    pub fn with_patch(&self, patch: &ConfigPatch) -> Result<Self, String> {
        let mut next = self.clone();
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

    /// Writes the file whole or not at all: a private (0600) temporary file renamed over it.
    pub fn save(&self) -> Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        crate::devices::write_private_atomic(file, self.to_text().as_bytes())
            .with_context(|| format!("saving host settings to {}", file.display()))
    }
}

/// A partial change to `HostConfig` from the control socket; fields left out stay as they are. `host_name: ""` and
/// `monitor: ""` (or `"auto"`) go back to the system's name and KWin's main monitor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigPatch {
    pub web_enabled: Option<bool>,
    pub virtual_display: Option<bool>,
    pub virtual_size: Option<(u32, u32)>,
    pub host_name: Option<String>,
    pub web_port: Option<u16>,
    pub monitor: Option<String>,
    pub codec: Option<String>,
    pub max_bitrate_kbps: Option<u32>,
    pub min_bitrate_kbps: Option<u32>,
    pub audio_enabled: Option<bool>,
    pub input_enabled: Option<bool>,
    pub discoverable: Option<bool>,
    pub auto_update: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("streamdeck-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn defaults_serve_the_browser_and_keep_streaming_with_the_monitors_off() {
        let c = HostConfig::default();
        assert!(c.web_enabled);
        assert!(c.virtual_display);
        assert_eq!(HostConfig::parse(""), c);
    }

    #[test]
    fn auto_update_spelling_and_persistence() {
        for value in ["on", "true", "1"] {
            assert!(HostConfig::parse(&format!("auto_update={value}")).auto_update);
        }
        for value in ["off", "false", "0", "invalid"] {
            assert!(!HostConfig::parse(&format!("auto_update={value}")).auto_update);
        }

        let dir = temp_dir("auto-update");
        let file = dir.join("host.conf");
        let mut config = HostConfig::load_from(file.clone());
        for enabled in [true, false] {
            let patch = serde_json::from_value(serde_json::json!({ "auto_update": enabled })).unwrap();
            config = config.with_patch(&patch).unwrap();
            config.save().unwrap();
            assert_eq!(HostConfig::load_from(file.clone()), config);
            let text = std::fs::read_to_string(&file).unwrap();
            assert_eq!(text.contains("auto_update=on\n"), enabled);
            assert!(!text.contains("auto_update=off"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_every_spelling_of_on_and_off() {
        for (text, web, virt) in [
            ("web=off\nvirtual_display=on\n", false, true),
            ("web = false\nvirtual_display = true", false, true),
            ("web=0\nvirtual_display=1", false, true),
            ("web=OFF\r\nvirtual_display=On\r\n", false, true),
            ("web=on\nvirtual_display=off", true, false),
        ] {
            let c = HostConfig::parse(text);
            assert_eq!((c.web_enabled, c.virtual_display), (web, virt), "{text:?}");
        }
    }

    #[test]
    fn ignores_junk_and_keeps_defaults() {
        let c = HostConfig::parse("garbage\nweb=maybe\nvirtual_display=\n=on\nunknown=off\nweb\n\u{1F600}=1\n");
        assert_eq!(c, HostConfig::default());
        // A bad line does not undo a good one.
        let c = HostConfig::parse("web=off\nweb=sometimes\n");
        assert!(!c.web_enabled);
    }

    #[test]
    fn survives_a_round_trip_on_disk() {
        let dir = temp_dir("roundtrip");
        let file = dir.join("streamdeck").join("host.conf");
        let mut c = HostConfig::load_from(file.clone());
        assert_eq!((c.web_enabled, c.virtual_display), (true, true), "missing file gives the defaults");
        c.virtual_display = false;
        c.save().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=on\nvirtual_display=off\nvirtual_size=1280x800\n");
        assert!(!HostConfig::load_from(file.clone()).virtual_display, "off is remembered");
        c.web_enabled = false;
        c.virtual_display = true;
        c.save().unwrap();
        assert!(!file.with_extension("conf.tmp").exists());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=off\nvirtual_display=on\nvirtual_size=1280x800\n");
        assert_eq!(HostConfig::load_from(file.clone()), c);
        c.virtual_size = (1920, 1080);
        c.save().unwrap();
        assert_eq!(HostConfig::load_from(file.clone()).virtual_size, (1920, 1080));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_virtual_size_and_keeps_the_default_for_junk() {
        assert_eq!(HostConfig::default().virtual_size, (1280, 800));
        for (text, size) in [
            ("virtual_size=1920x1080", (1920, 1080)),
            ("virtual_size = 2560X1440\r\n", (2560, 1440)),
            ("virtual_size=640x360", (640, 360)),
            ("virtual_size=3840x2160", (3840, 2160)),
            // Out of range, junk and empty values keep the default.
            ("virtual_size=639x400", (1280, 800)),
            ("virtual_size=1280x2161", (1280, 800)),
            ("virtual_size=0x0", (1280, 800)),
            ("virtual_size=-1280x800", (1280, 800)),
            ("virtual_size=99999999999x800", (1280, 800)),
            ("virtual_size=1280", (1280, 800)),
            ("virtual_size=1280x800x2", (1280, 800)),
            ("virtual_size=big", (1280, 800)),
            ("virtual_size=", (1280, 800)),
            ("virtual_size=\u{FF11}280x800", (1280, 800)),
            // A bad line does not undo a good one.
            ("virtual_size=1920x1200\nvirtual_size=huge", (1920, 1200)),
        ] {
            assert_eq!(HostConfig::parse(text).virtual_size, size, "{text:?}");
        }
    }

    #[test]
    fn save_reports_a_failure() {
        let dir = temp_dir("unwritable");
        std::fs::create_dir_all(&dir).unwrap();
        // The parent "directory" is a file, so neither create_dir_all nor the write can succeed.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let c = HostConfig::load_from(blocker.join("host.conf"));
        assert!(c.save().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_three_line_file_from_before_reads_and_writes_the_same() {
        let dir = temp_dir("compat");
        let file = dir.join("host.conf");
        std::fs::create_dir_all(&dir).unwrap();
        let old = "web=off\nvirtual_display=on\nvirtual_size=1920x1080\n";
        std::fs::write(&file, old).unwrap();
        let c = HostConfig::load_from(file.clone());
        assert_eq!(c, HostConfig { web_enabled: false, virtual_size: (1920, 1080), file: Some(file.clone()), ..HostConfig::default() });
        c.save().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), old, "no new keys while they are at their defaults");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_every_new_key() {
        let c = HostConfig::parse(
            "host_name= Gaming PC \nweb_port=48000\nmonitor=DP-2\ncodec=AV1\nmax_bitrate_kbps=80000\n\
             min_bitrate_kbps=4000\naudio=off\ninput=false\ndiscoverable=0\n",
        );
        assert_eq!(c.host_name.as_deref(), Some("Gaming PC"));
        assert_eq!(c.web_port, 48000);
        assert_eq!(c.monitor.as_deref(), Some("DP-2"));
        assert_eq!(c.codec, "av1");
        assert_eq!((c.max_bitrate_kbps, c.min_bitrate_kbps), (80_000, 4_000));
        assert!(!c.audio_enabled && !c.input_enabled && !c.discoverable);
        // Empty and auto mean the defaults.
        let c = HostConfig::parse("host_name=Gaming PC\nhost_name=\nmonitor=DP-2\nmonitor=auto\n");
        assert_eq!((c.host_name, c.monitor), (None, None));
    }

    #[test]
    fn new_keys_out_of_range_keep_their_defaults() {
        let d = HostConfig::default();
        for text in [
            "web_port=80",
            "web_port=65536",
            "web_port=-1",
            "web_port=port",
            "monitor=DP 2",
            "monitor=../../etc",
            "codec=vp9",
            "codec=",
            "max_bitrate_kbps=4999",
            "max_bitrate_kbps=250001",
            "min_bitrate_kbps=999",
            "min_bitrate_kbps=50001",
            "audio=maybe",
            "host_name=bad\u{7}name",
        ] {
            assert_eq!(HostConfig::parse(text), d, "{text:?}");
        }
        assert_eq!(HostConfig::parse(&format!("monitor={}", "a".repeat(65))).monitor, None);
        assert_eq!(HostConfig::parse(&format!("monitor={}", "a".repeat(64))).monitor, Some("a".repeat(64)));
        assert_eq!(HostConfig::parse(&format!("host_name={}", "n".repeat(49))).host_name, None);
        assert_eq!(HostConfig::parse("web_port=1024").web_port, 1024);
        assert_eq!(HostConfig::parse("web_port=65535").web_port, 65535);
    }

    #[test]
    fn the_bitrate_floor_never_exceeds_the_ceiling() {
        let c = HostConfig::parse("max_bitrate_kbps=6000\nmin_bitrate_kbps=40000\n");
        assert_eq!((c.max_bitrate_kbps, c.min_bitrate_kbps), (6_000, DEFAULT_MIN_BITRATE_KBPS));
        let c = HostConfig::parse("max_bitrate_kbps=6000\nmin_bitrate_kbps=6000\n");
        assert_eq!((c.max_bitrate_kbps, c.min_bitrate_kbps), (6_000, 6_000));
    }

    #[test]
    fn every_setting_survives_a_round_trip() {
        let dir = temp_dir("roundtrip-all");
        let file = dir.join("host.conf");
        let mut c = HostConfig::load_from(file.clone());
        c.host_name = Some("Gaming PC".into());
        c.web_port = 48001;
        c.monitor = Some("HDMI-A-1".into());
        c.codec = "h264".into();
        c.max_bitrate_kbps = 90_000;
        c.min_bitrate_kbps = 3_000;
        c.audio_enabled = false;
        c.input_enabled = false;
        c.discoverable = false;
        c.save().unwrap();
        assert_eq!(HostConfig::load_from(file.clone()), c);
        // Back to the defaults: their lines go.
        let back = HostConfig { file: Some(file.clone()), ..HostConfig::default() };
        back.save().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=on\nvirtual_display=on\nvirtual_size=1280x800\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_host_name_prefers_the_set_one() {
        let mut c = HostConfig::default();
        assert_eq!(c.effective_host_name(), crate::steam::read_hostname());
        c.host_name = Some("Gaming PC".into());
        assert_eq!(c.effective_host_name(), "Gaming PC");
    }

    #[test]
    fn patches_are_checked_whole_before_anything_changes() {
        let c = HostConfig::default();
        let ok = ConfigPatch {
            web_port: Some(48002),
            host_name: Some("Den".into()),
            codec: Some("HEVC".into()),
            max_bitrate_kbps: Some(50_000),
            min_bitrate_kbps: Some(10_000),
            virtual_size: Some((1920, 1080)),
            ..ConfigPatch::default()
        };
        let next = c.with_patch(&ok).unwrap();
        assert_eq!((next.web_port, next.host_name.as_deref(), next.codec.as_str()), (48002, Some("Den"), "hevc"));
        assert_eq!((next.max_bitrate_kbps, next.min_bitrate_kbps, next.virtual_size), (50_000, 10_000, (1920, 1080)));
        for bad in [
            ConfigPatch { web_port: Some(80), ..ok.clone() },
            ConfigPatch { codec: Some("vp9".into()), ..ok.clone() },
            ConfigPatch { monitor: Some("DP 1".into()), ..ok.clone() },
            ConfigPatch { host_name: Some("a\nb".into()), ..ok.clone() },
            ConfigPatch { max_bitrate_kbps: Some(1), ..ok.clone() },
            ConfigPatch { min_bitrate_kbps: Some(60_000), ..ok.clone() },
            ConfigPatch { virtual_size: Some((100, 100)), ..ok.clone() },
            // Fine on its own, but above the current ceiling.
            ConfigPatch { min_bitrate_kbps: Some(45_000), max_bitrate_kbps: Some(40_000), ..ConfigPatch::default() },
        ] {
            assert!(c.with_patch(&bad).is_err(), "{bad:?}");
        }
        assert_eq!(c, HostConfig::default(), "nothing changed");
        let json: ConfigPatch = serde_json::from_str(r#"{"monitor":"auto","host_name":""}"#).unwrap();
        let cleared = HostConfig { monitor: Some("DP-2".into()), host_name: Some("X".into()), ..c.clone() };
        let cleared = cleared.with_patch(&json).unwrap();
        assert_eq!((cleared.monitor, cleared.host_name), (None, None));
        assert!(serde_json::from_str::<ConfigPatch>(r#"{"web_prot":1}"#).is_err(), "typos are refused");
    }

    #[test]
    fn serializes_without_its_file() {
        let c = HostConfig::load_from(PathBuf::from("/nonexistent/streamdeck/host.conf"));
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["web_port"], 47990);
        assert_eq!(json["virtual_size"], serde_json::json!([1280, 800]));
        assert!(json.get("file").is_none());
    }
}
