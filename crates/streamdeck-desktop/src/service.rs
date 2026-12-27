//! Host state, lifecycle and start-on-login controls. Linux uses its systemd user unit and Windows manages the
//! host executable and the current user's Run key. Helper commands take fixed argument lists.

#[cfg(unix)]
use crate::cmd;
#[cfg(unix)]
use anyhow::{Result, bail};
use serde::Serialize;
use std::time::Duration;

#[cfg(unix)]
pub const UNIT: &str = "streamdeck-host.service";
/// What `systemctl show` is asked for; `parse_show` reads these.
#[cfg(unix)]
const SHOW_PROPERTIES: &str =
    "LoadState,ActiveState,SubState,UnitFileState,ActiveEnterTimestamp,MainPID";
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// Starting the host can take a while (GStreamer, KWin); systemd itself gives up long before this.
#[cfg(unix)]
const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(unix)]
pub const NOT_INSTALLED: &str = "The StreamDeck host service is not installed yet. Run scripts/host-autostart.sh from \
                                 the StreamDeck folder once (it installs and starts it), then try again.";
#[cfg(target_os = "windows")]
pub const NOT_INSTALLED: &str =
    "The StreamDeck host is missing. Run the StreamDeck Windows Installer.";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ServiceStatus {
    /// Host lifecycle controls are available. This field keeps its original name in snapshots.
    pub systemd_available: bool,
    /// The unit file or host executable exists.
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
#[cfg(unix)]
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
#[cfg(unix)]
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

#[cfg(unix)]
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
#[cfg(unix)]
pub fn action_args(action: ServiceAction) -> [&'static str; 3] {
    ["--user", action.verb(), UNIT]
}

/// The `systemctl --user` arguments that turn starting on login on or off.
#[cfg(unix)]
pub fn autostart_args(enabled: bool) -> [&'static str; 3] {
    ["--user", if enabled { "enable" } else { "disable" }, UNIT]
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no details")
}

#[cfg(unix)]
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

#[cfg(unix)]
pub fn control(action: ServiceAction) -> Result<()> {
    log::info!("Asking systemd to {} {UNIT}", action.verb());
    systemctl(&action_args(action))
}

#[cfg(unix)]
pub fn set_autostart(enabled: bool) -> Result<()> {
    log::info!(
        "Turning start-on-login {} for {UNIT}",
        if enabled { "on" } else { "off" }
    );
    systemctl(&autostart_args(enabled))
}

/// The `Uid:` line of `/proc/<pid>/status`: the real user id.
#[cfg(unix)]
pub fn parse_status_uid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

/// A `streamdeck-host` of this user runs, systemd's or not. Used to refuse editing the host's files behind its back
/// while its control socket does not answer.
#[cfg(unix)]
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
        // The kernel keeps 15 bytes of the name: "streamdeck-host" fits exactly.
        let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        comm.trim_end() == "streamdeck-host"
            && std::fs::read_to_string(dir.join("status"))
                .ok()
                .and_then(|s| parse_status_uid(&s))
                == Some(me)
    })
}

#[cfg(target_os = "windows")]
pub use windows::lifecycle::{
    configure_bundled_gstreamer, control, find_host_exe, host_process_running, set_autostart,
    status,
};

#[cfg(any(target_os = "windows", test))]
mod windows {
    const HOST_EXE: &str = "streamdeck-host.exe";
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE: &str = "StreamDeckHost";

    fn parse_tasklist_has_host(stdout: &str) -> bool {
        stdout.lines().any(|line| {
            line.trim_start()
                .strip_prefix('"')
                .and_then(|s| s.split_once("\","))
                .is_some_and(|(image, _)| image.eq_ignore_ascii_case(HOST_EXE))
        })
    }

    fn parse_reg_run_enabled(stdout: &str) -> bool {
        stdout.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields
                .next()
                .is_some_and(|value| value.eq_ignore_ascii_case(RUN_VALUE))
                && matches!(fields.next(), Some("REG_SZ" | "REG_EXPAND_SZ"))
                && fields.next().is_some()
        })
    }

    fn windows_run_set_args(exe: &str) -> [String; 9] {
        [
            "add",
            RUN_KEY,
            "/v",
            RUN_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            &format!("\"{exe}\""),
            "/f",
        ]
        .map(str::to_owned)
    }

    fn windows_run_delete_args() -> [&'static str; 5] {
        ["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]
    }

    #[cfg(target_os = "windows")]
    pub(super) mod lifecycle {
        use super::*;
        use crate::cmd;
        use crate::ipc_client::{HostRequest, IpcClient, default_socket_path};
        use crate::service::{
            NOT_INSTALLED, QUERY_TIMEOUT, ServiceAction, ServiceStatus, first_line,
        };
        use anyhow::{Context, Result, bail};
        use std::env;
        use std::os::windows::process::CommandExt;
        use std::path::{Path, PathBuf};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        fn env_path(key: &str) -> Option<PathBuf> {
            env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        }

        pub fn find_host_exe() -> Option<PathBuf> {
            [
                env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(Path::to_path_buf)),
                env_path("LOCALAPPDATA").map(|dir| dir.join("Programs").join("StreamDeck")),
                env_path("ProgramFiles").map(|dir| dir.join("StreamDeck")),
            ]
            .into_iter()
            .flatten()
            .map(|dir| dir.join(HOST_EXE))
            .find(|exe| exe.is_file())
        }

        fn query_autostart() -> bool {
            cmd::run(
                "reg.exe",
                &["query", RUN_KEY, "/v", RUN_VALUE],
                QUERY_TIMEOUT,
            )
            .is_ok_and(|out| out.success && parse_reg_run_enabled(&out.stdout))
        }

        fn query_host_process(timeout: Duration) -> Result<bool> {
            let out = cmd::run(
                "tasklist.exe",
                &[
                    "/FI",
                    "IMAGENAME eq streamdeck-host.exe",
                    "/FO",
                    "CSV",
                    "/NH",
                ],
                timeout,
            )
            .context("checking whether the StreamDeck host is running")?;
            if !out.success {
                bail!("tasklist failed: {}", first_line(&out.stderr));
            }
            Ok(parse_tasklist_has_host(&out.stdout))
        }

        pub fn host_process_running() -> bool {
            query_host_process(QUERY_TIMEOUT).unwrap_or(false)
        }

        pub fn status() -> ServiceStatus {
            let installed = find_host_exe().is_some();
            let process = query_host_process(QUERY_TIMEOUT);
            let running = process.as_ref().is_ok_and(|&running| running);
            let autostart = query_autostart();
            let (active_state, sub_state) = if running {
                ("active", "running")
            } else {
                ("inactive", "dead")
            };
            ServiceStatus {
                systemd_available: true,
                installed,
                running,
                autostart,
                active_state: active_state.into(),
                sub_state: sub_state.into(),
                unit_file_state: if autostart { "enabled" } else { "disabled" }.into(),
                error: process.err().map(|e| format!("{e:#}")),
                ..ServiceStatus::default()
            }
        }

        pub fn configure_bundled_gstreamer(command: &mut Command, dir: &Path) -> Result<()> {
            let plugins = dir.join("gst-plugins");
            if plugins.is_dir() {
                let path = env::var_os("PATH").unwrap_or_default();
                let path = env::join_paths(
                    std::iter::once(dir.to_path_buf()).chain(env::split_paths(&path)),
                )
                .context("building the bundled GStreamer PATH")?;
                let cache = env_path("LOCALAPPDATA")
                    .unwrap_or_else(env::temp_dir)
                    .join("streamdeck");
                std::fs::create_dir_all(&cache)
                    .context("creating the StreamDeck GStreamer cache directory")?;
                command
                    .env("PATH", path)
                    .env("GST_PLUGIN_PATH", plugins)
                    .env("GST_REGISTRY_1_0", cache.join("gst-registry-host.bin"));
            }
            Ok(())
        }

        fn start() -> Result<()> {
            if query_host_process(QUERY_TIMEOUT)? {
                return Ok(());
            }
            let exe = find_host_exe().context(NOT_INSTALLED)?;
            let dir = exe
                .parent()
                .context("locating the StreamDeck installation directory")?;
            let mut command = Command::new(&exe);
            configure_bundled_gstreamer(&mut command, dir)?;
            command
                .current_dir(dir)
                .creation_flags(cmd::CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("starting {}", exe.display()))?;
            Ok(())
        }

        fn wait_for_exit(timeout: Duration) -> Result<bool> {
            let deadline = Instant::now() + timeout;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(false);
                }
                match query_host_process(left.min(QUERY_TIMEOUT)) {
                    Ok(false) => return Ok(true),
                    Ok(true) => {}
                    Err(e) if Instant::now() >= deadline => {
                        log::debug!("Timed out checking whether the host exited: {e:#}");
                        return Ok(false);
                    }
                    Err(e) => return Err(e),
                }
                std::thread::sleep(
                    Duration::from_millis(150)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }

        fn stop() -> Result<()> {
            if !query_host_process(QUERY_TIMEOUT)? {
                return Ok(());
            }
            if let Err(e) = IpcClient::new(default_socket_path()).request(&HostRequest::Shutdown {})
            {
                log::debug!("Graceful host shutdown did not answer: {e}");
            }
            if wait_for_exit(Duration::from_secs(3))? {
                return Ok(());
            }
            let out = cmd::run(
                "taskkill.exe",
                &["/IM", HOST_EXE, "/T", "/F"],
                QUERY_TIMEOUT,
            )
            .context("stopping the StreamDeck host")?;
            if !out.success && query_host_process(QUERY_TIMEOUT)? {
                bail!("taskkill failed: {}", first_line(&out.stderr));
            }
            Ok(())
        }

        pub fn control(action: ServiceAction) -> Result<()> {
            match action {
                ServiceAction::Start => start(),
                ServiceAction::Stop => stop(),
                ServiceAction::Restart => {
                    stop()?;
                    if !wait_for_exit(Duration::from_secs(4))? {
                        bail!("The StreamDeck host is still running.");
                    }
                    start()
                }
            }
        }

        pub fn set_autostart(enabled: bool) -> Result<()> {
            let out = if enabled {
                let exe = find_host_exe().context(NOT_INSTALLED)?;
                let exe = exe
                    .to_str()
                    .context("the host executable path is not valid Unicode")?;
                let args = windows_run_set_args(exe);
                cmd::run(
                    "reg.exe",
                    &args.each_ref().map(String::as_str),
                    QUERY_TIMEOUT,
                )?
            } else {
                cmd::run("reg.exe", &windows_run_delete_args(), QUERY_TIMEOUT)?
            };
            if !out.success && (enabled || query_autostart()) {
                bail!("reg.exe failed: {}", first_line(&out.stderr));
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn recognizes_only_the_host_image_in_tasklist_csv() {
            assert!(parse_tasklist_has_host(
                "\"other.exe\",\"12\",\"Console\",\"1\",\"512 K\"\r\n\
                 \"StreamDeck-Host.exe\",\"6076\",\"Console\",\"1\",\"3,552 K\"\r\n"
            ));
            assert!(!parse_tasklist_has_host(
                "INFO: No tasks are running which match the specified criteria."
            ));
            assert!(!parse_tasklist_has_host(
                "\"other.exe\",\"12\",\"streamdeck-host.exe\""
            ));
            assert!(!parse_tasklist_has_host(
                "\"streamdeck-host.exe.bak\",\"12\""
            ));
        }

        #[test]
        fn recognizes_the_run_value_and_keeps_registry_arguments_fixed() {
            let exe = r"C:\Program Files\StreamDeck\streamdeck-host.exe";
            let quoted = format!("\"{exe}\"");
            assert!(parse_reg_run_enabled(&format!(
                "\r\n{RUN_KEY}\r\n    StreamDeckHost    REG_SZ    {quoted}\r\n"
            )));
            assert!(!parse_reg_run_enabled(
                "    StreamDeckHostOld    REG_SZ    demo"
            ));
            assert!(!parse_reg_run_enabled("    StreamDeckHost    REG_SZ    "));
            assert_eq!(
                windows_run_set_args(exe),
                [
                    "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &quoted, "/f"
                ]
            );
            assert_eq!(
                windows_run_delete_args(),
                ["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]
            );
        }
    }
}

#[cfg(all(test, unix))]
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
