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

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    }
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
                "fullscreen" => s.fullscreen = parse_bool(value),
                "ui_mode" if crate::theme::UiMode::from_str_tag(value).is_some() => {
                    s.ui_mode = Some(value.to_owned());
                }
                "sharpness" if crate::gl_video::Sharpness::from_tag(value).is_some() => {
                    s.sharpness = Some(value.to_owned());
                }
                "auto_update" => s.auto_update = parse_bool(value),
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
        static NEXT_TMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(file) = &self.file else { return };
        let seq = NEXT_TMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(file.file_name().unwrap_or_else(|| std::ffi::OsStr::new("client.conf")));
        tmp_name.push(format!(".tmp.{}.{}.{:016x}", std::process::id(), seq, rand::random::<u64>()));
        let tmp = file.with_file_name(tmp_name);
        let mut created_tmp = false;
        let result = (|| -> std::io::Result<()> {
            if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)?;
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                }
                #[cfg(not(unix))]
                std::fs::create_dir_all(parent)?;
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts.open(&tmp)?;
            created_tmp = true;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(self.to_text().as_bytes())?;
            f.sync_all()?;
            drop(f);
            let renamed = std::fs::rename(&tmp, file);
            #[cfg(target_os = "windows")]
            if let Err(e) = &renamed
                && matches!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                )
                && file.is_file()
            {
                std::fs::remove_file(file)?;
                return std::fs::rename(&tmp, file);
            }
            renamed
        })();
        if let Err(e) = result {
            if created_tmp {
                let _ = std::fs::remove_file(&tmp);
            }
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
            Settings::parse("ui_mode=phone\nsharpness=high\nauto_update=maybe"),
            Settings::default()
        );
    }

    #[test]
    fn parse_bool_accepts_all_case_insensitive_spellings_for_auto_update_and_fullscreen() {
        for raw in ["on", "ON", "yes", "Yes", "1", "true", "TRUE"] {
            let parsed = Settings::parse(&format!("auto_update={raw}\nfullscreen={raw}\n"));
            assert_eq!(parsed.auto_update, Some(true), "raw={raw}");
            assert_eq!(parsed.fullscreen, Some(true), "raw={raw}");
            assert_eq!(parsed.to_text(), "fullscreen=true\nauto_update=true\n");
        }
        for raw in ["off", "OFF", "no", "No", "0", "false", "FALSE"] {
            let parsed = Settings::parse(&format!("auto_update={raw}\nfullscreen={raw}\n"));
            assert_eq!(parsed.auto_update, Some(false), "raw={raw}");
            assert_eq!(parsed.fullscreen, Some(false), "raw={raw}");
            assert_eq!(parsed.to_text(), "fullscreen=false\nauto_update=false\n");
        }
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
            let dir_mode = std::fs::metadata(config.join("streamdeck"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            let mode = std::fs::metadata(config.join("streamdeck").join("client.conf"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&config).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn save_ignores_preexisting_conf_tmp_symlink_and_enforces_private_modes() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let config = std::env::temp_dir().join(format!(
            "streamdeck-settings-symlink-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::remove_dir_all(&config);
        let dir = config.join("streamdeck");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let victim = config.join("victim.txt");
        std::fs::write(&victim, "untouched").unwrap();
        let legacy_tmp = dir.join("client.conf.tmp");
        symlink(&victim, &legacy_tmp).unwrap();

        let file = dir.join("client.conf");
        let mut s = Settings::load_from(file.clone());
        s.auto_update = Some(true);
        s.save();

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(legacy_tmp.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Settings::load_from(file).auto_update, Some(true));

        std::fs::remove_dir_all(&config).unwrap();
    }
}
