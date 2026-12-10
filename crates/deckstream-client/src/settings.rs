//! Choices made with the in-stream shortcuts, kept across reconnects and restarts.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub hud: Option<String>,
    pub pacing: Option<String>,
    pub max_bitrate_kbps: Option<u32>,
    file: Option<PathBuf>,
}

impl Settings {
    pub fn load() -> Self {
        let dir = std::env::var_os("XDG_CONFIG_HOME")
            .or_else(|| std::env::var_os("APPDATA"))
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")));
        let Some(file) = dir.map(|d| d.join("deckstream").join("client.conf")) else { return Self::default() };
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
                "max_bitrate_kbps" => s.max_bitrate_kbps = value.parse().ok(),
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
        let result = file.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(file, self.to_text()));
        if let Err(e) = result {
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
