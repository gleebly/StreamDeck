//! Host settings kept across restarts: `~/.config/deckstream/host.conf`, one `key=value` per line.
//!
//! `web=on|off` serves the browser client or not. `virtual_display=on|off` is monitors-off streaming (on unless
//! turned off): with every monitor switched off, the Deck gets a KWin virtual output of `virtual_size=WxH` pixels
//! (default 1280x800, the Deck's screen) instead. The command line still wins for the run it starts (`--no-web`).

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    pub web_enabled: bool,
    pub virtual_display: bool,
    /// Width and height of the virtual display in pixels.
    pub virtual_size: (u32, u32),
    file: Option<PathBuf>,
}

/// The Steam Deck's own screen.
pub const DEFAULT_VIRTUAL_SIZE: (u32, u32) = (1280, 800);
const VIRTUAL_WIDTHS: std::ops::RangeInclusive<u32> = 640..=3840;
const VIRTUAL_HEIGHTS: std::ops::RangeInclusive<u32> = 360..=2160;

impl Default for HostConfig {
    fn default() -> Self {
        Self { web_enabled: true, virtual_display: true, virtual_size: DEFAULT_VIRTUAL_SIZE, file: None }
    }
}

/// `$XDG_CONFIG_HOME/deckstream/host.conf`, else `$HOME/.config/deckstream/host.conf`.
pub fn default_path() -> Option<PathBuf> {
    let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    non_empty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| Path::new(&home).join(".config")))
        .map(|dir| dir.join("deckstream").join("host.conf"))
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
    (VIRTUAL_WIDTHS.contains(&w) && VIRTUAL_HEIGHTS.contains(&h)).then_some((w, h))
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
                _ => {}
            }
        }
        config
    }

    fn to_text(&self) -> String {
        let (w, h) = self.virtual_size;
        let (web, virt) = (on_off(self.web_enabled), on_off(self.virtual_display));
        format!("web={web}\nvirtual_display={virt}\nvirtual_size={w}x{h}\n")
    }

    /// Writes the file whole or not at all: a temporary file renamed over it.
    pub fn save(&self) -> Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        let tmp = file.with_extension("conf.tmp");
        let result = file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&tmp, self.to_text()))
            .and_then(|()| std::fs::rename(&tmp, file));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("saving host settings to {}", file.display()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deckstream-config-{name}-{}", std::process::id()));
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
        let file = dir.join("deckstream").join("host.conf");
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
}
