//! The host's systemd user service (`deckstream-host.service`, set up by `scripts/host-autostart.sh`): its state, and
//! starting, stopping, restarting and autostart. Every call is `systemctl --user <verb> deckstream-host.service` with
//! a fixed argument list; nothing the WebView sends reaches the command line but the choice of verb.

use crate::cmd;
use anyhow::{Result, bail};
use serde::Serialize;
use std::time::Duration;

pub const UNIT: &str = "deckstream-host.service";
/// What `systemctl show` is asked for; `parse_show` reads these.
const SHOW_PROPERTIES: &str =
    "LoadState,ActiveState,SubState,UnitFileState,ActiveEnterTimestamp,MainPID";
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// Starting the host can take a while (GStreamer, KWin); systemd itself gives up long before this.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);
pub const NOT_INSTALLED: &str = "The DeckStream host service is not installed yet. Run scripts/host-autostart.sh from \
                                 the DeckStream folder once (it installs and starts it), then try again.";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ServiceStatus {
    /// `systemctl --user` answered.
    pub systemd_available: bool,
    /// The unit file exists.
    pub installed: bool,
    pub active_state: String,
    pub sub_state: String,
    /// Active (or on its way there).
    pub running: bool,
    /// Started on login.
    pub autostart: bool,
    pub unit_file_state: String,
    /// When it last became active, as systemd words it.
    pub since: Option<String>,
    pub main_pid: Option<u32>,
    pub error: Option<String>,
}

/// Reads `systemctl show -p ...` output (`Key=Value` lines).
pub fn parse_show(text: &str) -> ServiceStatus {
    let mut status = ServiceStatus {
        systemd_available: true,
        ..ServiceStatus::default()
    };
    let mut load_state = String::new();
    for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
        let value = value.trim();
        match key.trim() {
            "LoadState" => load_state = value.to_string(),
            "ActiveState" => status.active_state = value.to_string(),
            "SubState" => status.sub_state = value.to_string(),
            "UnitFileState" => status.unit_file_state = value.to_string(),
            "ActiveEnterTimestamp" if !value.is_empty() && value != "n/a" => {
                status.since = Some(value.to_string())
            }
            "MainPID" => status.main_pid = value.parse().ok().filter(|&pid| pid != 0),
            _ => {}
        }
    }
    status.installed = !load_state.is_empty() && load_state != "not-found";
    status.running = matches!(
        status.active_state.as_str(),
        "active" | "activating" | "reloading"
    );
    status.autostart = matches!(
        status.unit_file_state.as_str(),
        "enabled" | "enabled-runtime"
    );
    status
}

/// The service's state now. Never fails: what went wrong is in `error`.
pub fn status() -> ServiceStatus {
    match cmd::run(
        "systemctl",
        &["--user", "show", UNIT, "--property", SHOW_PROPERTIES],
        QUERY_TIMEOUT,
    ) {
        Ok(out) if out.success => parse_show(&out.stdout),
        Ok(out) => ServiceStatus {
            error: Some(format!(
                "systemctl --user show failed: {}",
                first_line(&out.stderr)
            )),
            ..ServiceStatus::default()
        },
        Err(e) => ServiceStatus {
            error: Some(format!("systemctl is not available: {e}")),
            ..ServiceStatus::default()
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
}

impl ServiceAction {
    fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

/// The `systemctl --user` arguments for `action`.
pub fn action_args(action: ServiceAction) -> [&'static str; 3] {
    ["--user", action.verb(), UNIT]
}

/// The `systemctl --user` arguments that turn starting on login on or off.
pub fn autostart_args(enabled: bool) -> [&'static str; 3] {
    ["--user", if enabled { "enable" } else { "disable" }, UNIT]
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no details")
}

fn systemctl(args: &[&str]) -> Result<()> {
    let installed = status();
    if let Some(e) = installed.error {
        bail!("{e}");
    }
    if !installed.installed {
        bail!("{NOT_INSTALLED}");
    }
    let out = cmd::run("systemctl", args, CONTROL_TIMEOUT)?;
    if !out.success {
        bail!(
            "systemctl {} failed: {}",
            args.join(" "),
            first_line(&out.stderr)
        );
    }
    Ok(())
}

pub fn control(action: ServiceAction) -> Result<()> {
    log::info!("Asking systemd to {} {UNIT}", action.verb());
    systemctl(&action_args(action))
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    log::info!(
        "Turning start-on-login {} for {UNIT}",
        if enabled { "on" } else { "off" }
    );
    systemctl(&autostart_args(enabled))
}

/// The `Uid:` line of `/proc/<pid>/status`: the real user id.
pub fn parse_status_uid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

/// A `deckstream-host` of this user runs, systemd's or not. Used to refuse editing the host's files behind its back
/// while its control socket does not answer.
pub fn host_process_running() -> bool {
    // SAFETY: getuid(2) takes no arguments, touches no memory of ours and cannot fail.
    let me = unsafe { libc::getuid() };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let dir = entry.path();
        // The kernel keeps 15 bytes of the name: "deckstream-host" fits exactly.
        let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        comm.trim_end() == "deckstream-host"
            && std::fs::read_to_string(dir.join("status"))
                .ok()
                .and_then(|s| parse_status_uid(&s))
                == Some(me)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_running_enabled_unit() {
        let s = parse_show(
            "LoadState=loaded\nActiveState=active\nSubState=running\nUnitFileState=enabled\n\
             ActiveEnterTimestamp=Sun 2026-12-20 01:20:33 AWST\nMainPID=769066\n",
        );
        assert!(s.systemd_available && s.installed && s.running && s.autostart);
        assert_eq!(
            (s.active_state.as_str(), s.sub_state.as_str()),
            ("active", "running")
        );
        assert_eq!(s.since.as_deref(), Some("Sun 2026-12-20 01:20:33 AWST"));
        assert_eq!(s.main_pid, Some(769_066));
    }

    #[test]
    fn reads_a_missing_unit() {
        let s = parse_show(
            "LoadState=not-found\nActiveState=inactive\nSubState=dead\nUnitFileState=\nMainPID=0\n",
        );
        assert!(!s.installed && !s.running && !s.autostart);
        assert_eq!((s.since, s.main_pid), (None, None));
    }

    #[test]
    fn reads_stopped_failed_disabled_and_odd_states() {
        for (text, running, autostart) in [
            (
                "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled",
                false,
                false,
            ),
            (
                "LoadState=loaded\nActiveState=failed\nUnitFileState=enabled",
                false,
                true,
            ),
            (
                "LoadState=loaded\nActiveState=activating\nUnitFileState=enabled-runtime",
                true,
                true,
            ),
            (
                "LoadState=loaded\nActiveState=deactivating\nUnitFileState=masked",
                false,
                false,
            ),
            (
                "LoadState=loaded\nActiveState=active\nUnitFileState=static\nActiveEnterTimestamp=n/a",
                true,
                false,
            ),
        ] {
            let s = parse_show(text);
            assert!(s.installed, "{text}");
            assert_eq!(
                (s.running, s.autostart, s.since),
                (running, autostart, None),
                "{text}"
            );
        }
        let junk = parse_show("garbage\n=\nMainPID=lots\n");
        assert!(!junk.installed && !junk.running);
        assert_eq!(junk.main_pid, None);
        assert_eq!(
            parse_show(""),
            ServiceStatus {
                systemd_available: true,
                ..ServiceStatus::default()
            }
        );
    }

    #[test]
    fn commands_are_fixed_argument_lists() {
        assert_eq!(action_args(ServiceAction::Start), ["--user", "start", UNIT]);
        assert_eq!(action_args(ServiceAction::Stop), ["--user", "stop", UNIT]);
        assert_eq!(
            action_args(ServiceAction::Restart),
            ["--user", "restart", UNIT]
        );
        assert_eq!(autostart_args(true), ["--user", "enable", UNIT]);
        assert_eq!(autostart_args(false), ["--user", "disable", UNIT]);
        assert!(serde_json::from_str::<ServiceAction>(r#""reload; rm -rf /""#).is_err());
        assert_eq!(
            serde_json::from_str::<ServiceAction>(r#""restart""#).unwrap(),
            ServiceAction::Restart
        );
    }

    #[test]
    fn reads_the_real_uid_from_proc_status() {
        assert_eq!(
            parse_status_uid("Name:\tx\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\n"),
            Some(1000)
        );
        assert_eq!(parse_status_uid("Name:\tx\n"), None);
        assert_eq!(parse_status_uid("Uid:\tabc\n"), None);
        let mine = std::fs::read_to_string("/proc/self/status").unwrap();
        // SAFETY: getuid(2) cannot fail.
        assert_eq!(parse_status_uid(&mine), Some(unsafe { libc::getuid() }));
    }
}
