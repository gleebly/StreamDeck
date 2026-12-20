//! Choices made with the in-stream shortcuts, kept across reconnects and restarts.

use std::path::{Path, PathBuf};

/// `deckstream` under `XDG_CONFIG_HOME`, `APPDATA` or `~/.config`, whichever is set first; `None` without any.
pub fn config_dir() -> Option<PathBuf> {
    let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    non_empty("XDG_CONFIG_HOME")
        .or_else(|| non_empty("APPDATA"))
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| Path::new(&home).join(".config")))
        .map(|d| d.join("deckstream"))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub hud: Option<String>,
    pub pacing: Option<String>,
    pub max_bitrate_kbps: Option<u32>,
    file: Option<PathBuf>,
}

impl Settings {
    pub fn load() -> Self {
        let Some(file) = config_dir().map(|d| d.join("client.conf")) else {
            return Self::default();
        };
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        Self { file: Some(file), ..Self::parse(&text) }
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
            let value = value.trim();
            match key.trim() {
                "hud" => s.hud = Some(value.to_string()),
                "pacing" => s.pacing = Some(value.to_string()),
                "max_bitrate_kbps" => {
                    s.max_bitrate_kbps = value
                        .parse::<u32>()
                        .ok()
                        .filter(|&v| v > 0)
                        .map(|v| v.clamp(2_000, 300_000));
                }
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let mut text = String::new();
        let bitrate = self.max_bitrate_kbps.map(|b| b.to_string());
        for (key, value) in [("hud", &self.hud), ("pacing", &self.pacing), ("max_bitrate_kbps", &bitrate)] {
            if let Some(value) = value {
                text += &format!("{key}={value}\n");
            }
        }
        text
    }

    pub fn save(&self) {
        let Some(file) = &self.file else { return };
        let tmp = file.with_extension("conf.tmp");
        let result = file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&tmp, self.to_text()))
            .and_then(|()| std::fs::rename(&tmp, file));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            log::warn!("Could not save settings to {}: {e}", file.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_a_round_trip_and_ignores_junk() {
        let s = Settings { hud: Some("OFF".into()), max_bitrate_kbps: Some(85_000), ..Default::default() };
        assert_eq!(Settings::parse(&s.to_text()), s);
        assert_eq!(Settings::parse("garbage\nmax_bitrate_kbps=lots\n"), Settings::default());
    }
}
