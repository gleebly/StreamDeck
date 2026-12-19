//! Host settings kept across restarts: `~/.config/deckstream/host.conf`, one `key=value` per line.
//!
//! `web=on|off` serves the browser client or not; `virtual_display=on|off` is read by the virtual display (a later
//! change). The command line still wins for the run it starts (`--no-web`).

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    pub web_enabled: bool,
    pub virtual_display: bool,
    file: Option<PathBuf>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self { web_enabled: true, virtual_display: false, file: None }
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
            let Some(value) = parse_bool(value) else { continue };
            match key.trim() {
                "web" => config.web_enabled = value,
                "virtual_display" => config.virtual_display = value,
                _ => {}
            }
        }
        config
    }

    fn to_text(&self) -> String {
        format!("web={}\nvirtual_display={}\n", on_off(self.web_enabled), on_off(self.virtual_display))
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
    fn defaults_serve_the_browser_without_a_virtual_display() {
        let c = HostConfig::default();
        assert!(c.web_enabled);
        assert!(!c.virtual_display);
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
        assert_eq!((c.web_enabled, c.virtual_display), (true, false), "missing file gives the defaults");
        c.web_enabled = false;
        c.virtual_display = true;
        c.save().unwrap();
        assert!(!file.with_extension("conf.tmp").exists());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "web=off\nvirtual_display=on\n");
        assert_eq!(HostConfig::load_from(file.clone()), c);
        let _ = std::fs::remove_dir_all(&dir);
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
