//! Choices made with the in-stream shortcuts, kept across reconnects and restarts.

use std::path::{Path, PathBuf};

/// `streamdeck` under `XDG_CONFIG_HOME`, `APPDATA` or `~/.config`, whichever is set first; `None` without any.
pub fn config_dir() -> Option<PathBuf> {
    let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    non_empty("XDG_CONFIG_HOME")
        .or_else(|| non_empty("APPDATA"))
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| Path::new(&home).join(".config")))
        .map(|d| d.join("streamdeck"))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub hud: Option<String>,
    pub pacing: Option<String>,
    pub max_bitrate_kbps: Option<u32>,
    pub fullscreen: Option<bool>,
    pub ui_mode: Option<String>,
    pub sharpness: Option<String>,
    pub auto_update: Option<bool>,
    file: Option<PathBuf>,
}

impl Settings {
    pub fn load() -> Self {
        let Some(file) = config_dir().map(|d| d.join("client.conf")) else {
            return Self::default();
        };
        Self::load_from(file)
    }

    /// The settings in `file`, or while there is none those of the same file from before the app was renamed.
    fn load_from(file: PathBuf) -> Self {
        let text = std::fs::read_to_string(&file)
            .or_else(|e| match file.parent().and_then(Path::parent) {
                Some(config) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::read_to_string(config.join("deckstream").join("client.conf"))
                }
                _ => Err(e),
            })
            .unwrap_or_default();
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
                "fullscreen" => {
                    s.fullscreen = match value {
                        "true" | "1" | "on" | "yes" => Some(true),
                        "false" | "0" | "off" | "no" => Some(false),
                        _ => None,
                    };
                }
                "ui_mode" if crate::theme::UiMode::from_str_tag(value).is_some() => {
                    s.ui_mode = Some(value.to_owned());
                }
                "sharpness" if crate::gl_video::Sharpness::from_tag(value).is_some() => {
                    s.sharpness = Some(value.to_owned());
                }
                "auto_update" => {
                    if let Ok(value) = value.parse() {
                        s.auto_update = Some(value);
                    }
                }
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let mut text = String::new();
        let bitrate = self.max_bitrate_kbps.map(|b| b.to_string());
        let fullscreen = self.fullscreen.map(|f| if f { "true" } else { "false" }.to_string());
        let auto_update = self.auto_update.map(|value| value.to_string());
        for (key, value) in [
            ("hud", &self.hud),
            ("pacing", &self.pacing),
            ("max_bitrate_kbps", &bitrate),
            ("fullscreen", &fullscreen),
            ("ui_mode", &self.ui_mode),
            ("sharpness", &self.sharpness),
            ("auto_update", &auto_update),
        ] {
            if let Some(value) = value {
                text += &format!("{key}={value}\n");
            }
        }
        text
    }

    pub fn save(&self) {
        use std::io::Write;
        let Some(file) = &self.file else { return };
        let tmp = file.with_extension("conf.tmp");
        let result = (|| -> std::io::Result<()> {
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts.open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(self.to_text().as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, file)
        })();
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
    fn display_and_update_preferences_round_trip() {
        for (mode, sharpness, auto) in [
            ("auto", "off", false),
            ("handheld", "subtle", true),
            ("desktop", "crisp", false),
            ("tv", "off", true),
        ] {
            let settings = Settings::parse(&format!(
                "ui_mode={mode}\nsharpness={sharpness}\nauto_update={auto}\n"
            ));
            assert_eq!(settings.ui_mode.as_deref(), Some(mode));
            assert_eq!(settings.sharpness.as_deref(), Some(sharpness));
            assert_eq!(settings.auto_update, Some(auto));
            assert_eq!(Settings::parse(&settings.to_text()), settings);
        }
        assert_eq!(
            Settings::parse("ui_mode=phone\nsharpness=high\nauto_update=1"),
            Settings::default()
        );
    }

    #[test]
    fn survives_a_round_trip_and_ignores_junk() {
        let s = Settings {
            hud: Some("OFF".into()),
            max_bitrate_kbps: Some(85_000),
            fullscreen: Some(true),
            ..Default::default()
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
        assert_eq!(Settings::parse("garbage\nmax_bitrate_kbps=lots\nfullscreen=maybe\n"), Settings::default());
    }

    #[test]
    fn settings_from_before_the_rename_carry_over_until_new_ones_are_saved() {
        let config = std::env::temp_dir().join(format!("streamdeck-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&config);
        std::fs::create_dir_all(config.join("deckstream")).unwrap();
        std::fs::write(config.join("deckstream").join("client.conf"), "pacing=LOW-LAG\nmax_bitrate_kbps=85000\n").unwrap();
        let file = config.join("streamdeck").join("client.conf");
        let mut s = Settings::load_from(file.clone());
        assert_eq!((s.pacing.as_deref(), s.max_bitrate_kbps), (Some("LOW-LAG"), Some(85_000)));
        s.max_bitrate_kbps = Some(40_000);
        s.save();
        std::fs::write(config.join("deckstream").join("client.conf"), "pacing=VSYNC\n").unwrap();
        let s = Settings::load_from(file);
        assert_eq!((s.pacing.as_deref(), s.max_bitrate_kbps), (Some("LOW-LAG"), Some(40_000)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(config.join("streamdeck").join("client.conf"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&config).unwrap();
    }
}
