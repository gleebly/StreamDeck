use crate::steam::AppLaunchInfo;
#[cfg(any(target_os = "linux", test))]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

/// PipeWire/Pulse null sink that receives audio ONLY from the isolated game/app.
#[cfg(any(target_os = "linux", test))]
pub const APP_AUDIO_SINK_NAME: &str = "streamdeck_app_audio";
#[cfg(target_os = "linux")]
pub const APP_AUDIO_MONITOR_NAME: &str = "streamdeck_app_audio.monitor";

/// Metadata about a compositor window returned by KWin (`WindowsRunner` + `getWindowInfo`).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KwinWindow {
    pub uuid: String,
    pub pid: u32,
    pub caption: String,
    pub resource_class: String,
    pub resource_name: String,
    pub desktop_file: String,
    /// `[x, y, width, height]` in logical compositor pixels.
    pub rect: [i32; 4],
    pub fullscreen: bool,
    pub minimized: bool,
    pub skip_taskbar: bool,
    pub has_transient_parent: bool,
    pub exclude_from_capture: bool,
    pub win_type: i32,
}

/// Rank tuple for comparing matched candidate windows (higher is better).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowRank {
    pub tier: u8,
    pub non_minimized: bool,
    pub fullscreen: bool,
    pub non_transient: bool,
    pub area: i64,
}

/// Events emitted by [`IsolatedAppController`] to the host main loop.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone)]
pub enum IsolatedAppEvent {
    AudioReady(String),
    AudioUnavailable,
    Attached {
        node_id: u32,
        title: String,
        rect: [i32; 4],
        desktop: Option<[i32; 4]>,
    },
    Moved {
        rect: [i32; 4],
        desktop: Option<[i32; 4]>,
    },
    Closed {
        app_name: String,
    },
}

/// Extracts KWin's `{uuid}` from a `WindowsRunner` match id such as `"0_{8812e412-...}"`.
#[cfg(any(target_os = "linux", test))]
pub fn parse_runner_match_uuid(match_id: &str) -> Option<&str> {
    let trimmed = match_id.strip_prefix("0_").unwrap_or(match_id);
    let start = trimmed.find('{')?;
    let candidate = &trimmed[start..];
    if candidate.starts_with('{') && candidate.ends_with('}') && candidate.len() > 2 {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn normalize_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for ch in s.chars() {
        if matches!(ch, '™' | '®' | '©') {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn is_excluded_caption_app(win: &KwinWindow) -> bool {
    const BLOCKED: &[&str] = &[
        "floorp",
        "firefox",
        "chrom",
        "brave",
        "konsole",
        "kitty",
        "alacritty",
        "dolphin",
        "code",
        "vscodium",
        "discord",
        "obs",
        "steam",
        "wezterm",
        "ghostty",
        "thunderbird",
        "slack",
        "telegram",
    ];
    let fields = [
        win.resource_class.to_ascii_lowercase(),
        win.resource_name.to_ascii_lowercase(),
        win.desktop_file.to_ascii_lowercase(),
    ];
    fields
        .iter()
        .any(|f| !f.is_empty() && BLOCKED.iter().any(|b| f.contains(b)))
}

#[cfg(any(target_os = "linux", test))]
fn is_disqualified_window(win: &KwinWindow) -> bool {
    if win.win_type != 0
        || win.skip_taskbar
        || win.exclude_from_capture
        || win.rect[2] < 100
        || win.rect[3] < 100
    {
        return true;
    }
    if win.resource_class.eq_ignore_ascii_case("steam")
        || win.resource_name.eq_ignore_ascii_case("steamwebhelper")
    {
        return true;
    }
    let class_lower = win.resource_class.to_ascii_lowercase();
    let df_lower = win.desktop_file.to_ascii_lowercase();
    class_lower.contains("streamdeck") || df_lower.contains("streamdeck")
}

/// Scores a window against `app` and `game_pids`, returning `None` if it does not match.
#[cfg(any(target_os = "linux", test))]
pub fn window_match_rank(
    win: &KwinWindow,
    app: &AppLaunchInfo,
    game_pids: &HashSet<u32>,
    proc_paths: &HashMap<u32, String>,
) -> Option<WindowRank> {
    if is_disqualified_window(win) {
        return None;
    }
    let expected_class = format!("steam_app_{}", app.app_id);
    let tier = if !app.is_non_steam && win.resource_class.eq_ignore_ascii_case(&expected_class) {
        4
    } else if win.pid > 0 && game_pids.contains(&win.pid) {
        3
    } else if win.pid > 0
        && proc_paths
            .get(&win.pid)
            .is_some_and(|p| crate::steam::path_matches_app(p, app))
    {
        2
    } else if !is_excluded_caption_app(win) {
        let norm_app = normalize_title(&app.name);
        let norm_cap = normalize_title(&win.caption);
        if norm_app.len() >= 4 && (norm_cap == norm_app || norm_cap.contains(&norm_app)) {
            1
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(WindowRank {
        tier,
        fullscreen: win.fullscreen,
        non_transient: !win.has_transient_parent,
        non_minimized: !win.minimized,
        area: i64::from(win.rect[2]) * i64::from(win.rect[3]),
    })
}

/// Picks the strongest matching window for `app` (preferring exact class/PID match, visible,
/// fullscreen, non-transient, largest area).
#[cfg(any(target_os = "linux", test))]
pub fn pick_best_window<'a>(
    windows: &'a [KwinWindow],
    app: &AppLaunchInfo,
    game_pids: &HashSet<u32>,
    proc_paths: &HashMap<u32, String>,
) -> Option<(&'a KwinWindow, WindowRank)> {
    windows
        .iter()
        .filter_map(|w| window_match_rank(w, app, game_pids, proc_paths).map(|r| (w, r)))
        .max_by_key(|(_, rank)| *rank)
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PwAudioNode {
    pub node_id: u32,
    pub serial: Option<u32>,
    pub client_pid: Option<u32>,
    pub is_virtual: bool,
    pub app_name: String,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PactlSinkInput {
    pub index: u32,
    pub sink: u32,
    pub object_id: Option<u32>,
    pub process_id: Option<u32>,
    pub app_name: String,
    pub is_virtual: bool,
}

#[cfg(any(target_os = "linux", test))]
fn json_u64(v: Option<&serde_json::Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

#[cfg(any(target_os = "linux", test))]
fn json_u32(v: Option<&serde_json::Value>) -> Option<u32> {
    json_u64(v).and_then(|n| u32::try_from(n).ok())
}

#[cfg(any(target_os = "linux", test))]
fn json_pid(v: Option<&serde_json::Value>) -> Option<u32> {
    // Ignore PID 0/1/2 (sandboxed Flatpak / Pressure Vessel reports pid 2 inside its namespace).
    json_u32(v).filter(|&pid| pid > 2)
}

#[cfg(any(target_os = "linux", test))]
fn json_is_true(v: Option<&serde_json::Value>) -> bool {
    match v {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// Parses `pw-dump` output into playback audio stream nodes resolved to real host PIDs via
/// `PipeWire:Interface:Client`'s `pipewire.sec.pid`.
#[cfg(any(target_os = "linux", test))]
pub fn parse_pw_dump_audio_nodes(json: &str) -> anyhow::Result<Vec<PwAudioNode>> {
    let items: Vec<serde_json::Value> = serde_json::from_str(json)?;

    // Pass 1: map PipeWire client IDs to real kernel SO_PEERCRED PIDs.
    let mut client_pids: HashMap<u64, u32> = HashMap::new();
    for item in &items {
        if item.get("type").and_then(|v| v.as_str()) != Some("PipeWire:Interface:Client") {
            continue;
        }
        let Some(id) = json_u64(item.get("id")) else {
            continue;
        };
        let Some(props) = item.pointer("/info/props").and_then(|v| v.as_object()) else {
            continue;
        };
        if let Some(pid) =
            json_pid(props.get("pipewire.sec.pid")).or_else(|| json_pid(props.get("application.process.id")))
        {
            client_pids.insert(id, pid);
        }
    }

    // Pass 2: collect Stream/Output/Audio nodes and resolve their client PIDs.
    let mut out = Vec::new();
    for item in &items {
        if item.get("type").and_then(|v| v.as_str()) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(node_id) = json_u32(item.get("id")) else {
            continue;
        };
        let Some(props) = item.pointer("/info/props").and_then(|v| v.as_object()) else {
            continue;
        };
        if props.get("media.class").and_then(|v| v.as_str()) != Some("Stream/Output/Audio") {
            continue;
        }
        let serial = json_u32(props.get("object.serial"));
        let client_id = json_u64(props.get("client.id"));
        let is_virtual = json_is_true(props.get("node.virtual")) || client_id.is_none();
        let client_pid = client_id
            .and_then(|cid| client_pids.get(&cid).copied())
            .or_else(|| json_pid(props.get("application.process.id")));
        let app_name = props
            .get("application.name")
            .or_else(|| props.get("node.name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(PwAudioNode {
            node_id,
            serial,
            client_pid,
            is_virtual,
            app_name,
        });
    }
    Ok(out)
}

/// Parses `pactl -f json list sink-inputs`.
#[cfg(any(target_os = "linux", test))]
pub fn parse_pactl_sink_inputs(json: &str) -> anyhow::Result<Vec<PactlSinkInput>> {
    let items: Vec<serde_json::Value> = serde_json::from_str(json)?;
    let mut out = Vec::new();
    for item in items {
        let index = json_u32(item.get("index")).ok_or_else(|| anyhow::anyhow!("missing sink-input index"))?;
        let sink = json_u32(item.get("sink")).ok_or_else(|| anyhow::anyhow!("missing sink-input sink"))?;
        let props = item.get("properties").and_then(|v| v.as_object());
        let object_id = props.and_then(|p| json_u32(p.get("object.id")));
        let process_id = props.and_then(|p| json_pid(p.get("application.process.id")));
        let is_virtual = props.is_some_and(|p| json_is_true(p.get("node.virtual")));
        let app_name = props
            .and_then(|p| {
                p.get("application.name")
                    .or_else(|| p.get("node.name"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("")
            .to_string();
        out.push(PactlSinkInput {
            index,
            sink,
            object_id,
            process_id,
            app_name,
            is_virtual,
        });
    }
    Ok(out)
}

/// Parses `pactl -f json list sinks` into `sink_index -> sink_name`.
#[cfg(any(target_os = "linux", test))]
pub fn parse_pactl_sinks(json: &str) -> anyhow::Result<HashMap<u32, String>> {
    let items: Vec<serde_json::Value> = serde_json::from_str(json)?;
    let mut out = HashMap::new();
    for item in items {
        if let (Some(idx), Some(name)) = (
            json_u32(item.get("index")),
            item.get("name").and_then(|v| v.as_str()),
        ) {
            out.insert(idx, name.to_string());
        } else {
            anyhow::bail!("invalid pactl sink");
        }
    }
    Ok(out)
}

/// Returns `(sink_input_index, resolved_pid, app_name)` for non-virtual playback streams belonging
/// to `target_pids` that are not already routed to `app_sink_index`.
#[cfg(any(target_os = "linux", test))]
pub fn match_app_audio_streams(
    sink_inputs: &[PactlSinkInput],
    pw_nodes: &[PwAudioNode],
    app_sink_index: Option<u32>,
    target_pids: &HashSet<u32>,
) -> Vec<(u32, u32, String)> {
    if target_pids.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for si in sink_inputs {
        if si.is_virtual || app_sink_index == Some(si.sink) {
            continue;
        }
        let pw_match = pw_nodes
            .iter()
            .find(|n| n.serial == Some(si.index))
            .or_else(|| {
                si.object_id
                    .and_then(|oid| pw_nodes.iter().find(|n| n.node_id == oid))
            });
        if pw_match.is_some_and(|n| n.is_virtual) {
            continue;
        }
        let resolved_pid = pw_match.and_then(|n| n.client_pid).or(si.process_id);
        if let Some(pid) = resolved_pid
            && target_pids.contains(&pid)
        {
            let name = if !si.app_name.is_empty() {
                si.app_name.clone()
            } else {
                pw_match.map(|n| n.app_name.clone()).unwrap_or_default()
            };
            matches.push((si.index, pid, name));
        }
    }
    matches
}

#[cfg(any(target_os = "linux", test))]
fn argument_matches_app_sink(argument: &str) -> bool {
    argument
        .split_whitespace()
        .any(|tok| tok == format!("sink_name={APP_AUDIO_SINK_NAME}"))
}

#[cfg(target_os = "linux")]
fn run_cmd(prog: &str, args: &[&str]) -> anyhow::Result<String> {
    // Let coreutils enforce a deadline while output() drains both pipes (pw-dump can be large).
    let out = Command::new("timeout")
        .args(["--kill-after=0.2s", "1s", prog])
        .args(args)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_PRELOAD")
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "{prog} {args:?} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8(out.stdout)?)
}

#[cfg(target_os = "linux")]
fn pactl(args: &[&str]) -> anyhow::Result<String> {
    run_cmd("pactl", args)
}

#[cfg(target_os = "linux")]
type Pactl = fn(&[&str]) -> anyhow::Result<String>;

#[cfg(target_os = "linux")]
pub(crate) fn get_default_sink() -> Option<String> {
    default_sink(pactl)
}

#[cfg(target_os = "linux")]
fn default_sink(run: Pactl) -> Option<String> {
    let name = run(&["get-default-sink"]).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(target_os = "linux")]
fn list_pactl_sinks() -> anyhow::Result<HashMap<u32, String>> {
    parse_pactl_sinks(&run_cmd("pactl", &["-f", "json", "list", "sinks"])?)
}

#[cfg(target_os = "linux")]
fn list_pactl_sink_inputs() -> anyhow::Result<Vec<PactlSinkInput>> {
    parse_pactl_sink_inputs(&run_cmd("pactl", &["-f", "json", "list", "sink-inputs"])?)
}

#[cfg(target_os = "linux")]
fn move_sink_input(index: u32, sink_name: &str) -> bool {
    run_cmd("pactl", &["move-sink-input", &index.to_string(), sink_name]).is_ok()
}

// Hold the lease through Drop. A reconnect must never unload another watcher's live module.
#[cfg(target_os = "linux")]
static SINK_LOCK: Mutex<()> = Mutex::new(());

#[cfg(target_os = "linux")]
fn app_modules(run: Pactl) -> anyhow::Result<Vec<u32>> {
    // PipeWire's JSON module list can omit the index. The short format always starts
    // with the numeric ID, followed by the module name and its arguments.
    parse_app_modules(&run(&["list", "short", "modules"])?)
}

#[cfg(any(target_os = "linux", test))]
fn parse_app_modules(list: &str) -> anyhow::Result<Vec<u32>> {
    let mut ids = Vec::new();
    for line in list.lines().filter(|line| !line.trim().is_empty()) {
        let mut fields = line.splitn(4, '\t');
        // Other PipeWire modules can have multi-line arguments with no index on continuation lines.
        let index = fields.next().unwrap_or_default();
        if fields.next() == Some("module-null-sink") && fields.next().is_some_and(argument_matches_app_sink) {
            ids.push(index.parse::<u32>()?);
        }
    }
    Ok(ids)
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct OriginalSink {
    object_id: Option<u32>,
    process_id: Option<u32>,
    app_name: String,
    name: String,
}

#[cfg(target_os = "linux")]
impl OriginalSink {
    fn new(input: &PactlSinkInput, name: &str) -> Self {
        Self {
            object_id: input.object_id,
            process_id: input.process_id,
            app_name: input.app_name.clone(),
            name: name.to_owned(),
        }
    }

    fn matches(&self, input: &PactlSinkInput) -> bool {
        self.object_id == input.object_id && self.process_id == input.process_id && self.app_name == input.app_name
    }
}

#[cfg(target_os = "linux")]
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct AudioLease {
    module_id: u32,
    original_sinks: HashMap<u32, OriginalSink>,
}

#[cfg(target_os = "linux")]
impl AudioLease {
    fn persist(&self, path: &Path) -> anyhow::Result<()> {
        crate::devices::write_private_atomic(path, &serde_json::to_vec(self)?)
    }
}

#[cfg(target_os = "linux")]
fn audio_lease_path() -> PathBuf {
    let directory = |key| std::env::var_os(key).map(PathBuf::from).filter(|p| p.is_absolute());
    directory("XDG_RUNTIME_DIR")
        .or_else(|| directory("XDG_STATE_HOME"))
        .or_else(|| directory("HOME").map(|home| home.join(".local/state")))
        .map(|dir| dir.join("streamdeck"))
        .unwrap_or_else(crate::devices::config_dir)
        .join("isolated-audio-lease.json")
}

#[cfg(target_os = "linux")]
fn remove_audio_lease(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(target_os = "linux")]
fn restore_streams(run: Pactl, original: Option<&AudioLease>) -> anyhow::Result<()> {
    let sinks = parse_pactl_sinks(&run(&["-f", "json", "list", "sinks"])?)?;
    let Some((&app_idx, _)) = sinks.iter().find(|(_, name)| name.as_str() == APP_AUDIO_SINK_NAME) else {
        return Ok(());
    };
    let valid = |name: &String| name != APP_AUDIO_SINK_NAME && sinks.values().any(|n| n == name);
    let fallback = default_sink(run)
        .filter(valid)
        .or_else(|| sinks.values().find(|n| valid(n)).cloned());
    let inputs = || parse_pactl_sink_inputs(&run(&["-f", "json", "list", "sink-inputs"])?);
    let mut moved = false;
    for input in inputs()?.iter().filter(|i| i.sink == app_idx) {
        let dest = original
            .and_then(|lease| lease.original_sinks.get(&input.index))
            .filter(|saved| saved.matches(input))
            .map(|saved| &saved.name)
            .filter(|n| valid(n))
            .or(fallback.as_ref())
            .ok_or_else(|| anyhow::anyhow!("no output available for restoration"))?;
        match run(&["move-sink-input", &input.index.to_string(), dest]) {
            Ok(_) => log::info!("Moved isolated sink-input {} back to {dest}", input.index),
            Err(e) => log::warn!("Failed to move isolated sink-input {} to {dest}: {e:#}", input.index),
        }
        moved = true;
    }
    if moved {
        anyhow::ensure!(
            !inputs()?.iter().any(|i| i.sink == app_idx),
            "streams remain on isolated sink"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn cleanup_module(run: Pactl, id: u32, original: Option<&AudioLease>) -> anyhow::Result<()> {
    for attempt in 1..=3 {
        // IDs may have been reused after a PipeWire restart. Verify before restoring and unloading.
        let result = (|| {
            if !app_modules(run)?.contains(&id) {
                return Ok(());
            }
            restore_streams(run, original)?;
            run(&["unload-module", &id.to_string()])?;
            anyhow::ensure!(!app_modules(run)?.contains(&id), "module still loaded");
            Ok(())
        })();
        match result {
            Ok(()) => return Ok(()),
            Err(e) => log::warn!("Isolated audio cleanup attempt {attempt} for module {id} failed: {e:#}"),
        }
        std::thread::sleep(Duration::from_millis(80 * attempt));
    }
    anyhow::bail!("could not confirm removal of isolated audio module {id}")
}

#[cfg(target_os = "linux")]
fn cleanup_stale_locked(path: &Path, run: Pactl) -> anyhow::Result<()> {
    let modules = app_modules(run)?;
    if !modules.is_empty() {
        let original: Option<AudioLease> = match std::fs::read(path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // Restore the recorded routes before cleaning up any untracked modules.
        let leased_module = original.as_ref().filter(|lease| modules.contains(&lease.module_id));
        if let Some(lease) = leased_module {
            cleanup_module(run, lease.module_id, Some(lease))?;
        }
        for id in modules {
            if leased_module.is_none_or(|lease| lease.module_id != id) {
                cleanup_module(run, id, None)?;
            }
        }
    }
    remove_audio_lease(path)
}

#[cfg(target_os = "linux")]
pub fn cleanup_stale_app_sinks() {
    let _guard = SINK_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if let Err(e) = cleanup_stale_locked(&audio_lease_path(), pactl) {
        log::warn!("Could not clean up stale isolated audio: {e:#}");
    }
}

/// Routes the selected app's playback to a temporary null sink. The isolated Deck
/// captures that sink's monitor while concurrent desktop audio can capture the
/// desktop output's monitor as usual. Other apps keep their existing output routes.
/// The lease records each original output before moving its stream so teardown
/// or host startup can restore the route.
#[cfg(target_os = "linux")]
pub struct AppAudioRouter {
    _lease: MutexGuard<'static, ()>,
    lease_path: PathBuf,
    pactl: Pactl,
    last_checked: Instant,
    streams: RoutedStreams,
    last_target_pids: HashSet<u32>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct RoutedStreams {
    lease: AudioLease,
    checked_non_matching: HashSet<u32>,
}

#[cfg(target_os = "linux")]
impl AppAudioRouter {
    pub fn start() -> anyhow::Result<Self> {
        let lease = SINK_LOCK
            .try_lock()
            .map_err(|_| anyhow::anyhow!("previous isolated audio session still closing"))?;
        let lease_path = audio_lease_path();
        cleanup_stale_locked(&lease_path, pactl)?;
        let prev_default = get_default_sink();
        let sink_arg = format!("sink_name={APP_AUDIO_SINK_NAME}");
        let out = run_cmd(
            "pactl",
            &[
                "load-module",
                "module-null-sink",
                &sink_arg,
                "sink_properties=device.description=StreamDeck_Game_Audio,priority.session=0",
            ],
        )?;
        let module_id = out
            .trim()
            .parse::<u32>()
            .map_err(|e| anyhow::anyhow!("Unexpected pactl module id output: {e}"))?;

        let router = Self {
            _lease: lease,
            lease_path,
            pactl,
            last_checked: Instant::now(),
            streams: RoutedStreams {
                lease: AudioLease {
                    module_id,
                    ..AudioLease::default()
                },
                ..RoutedStreams::default()
            },
            last_target_pids: HashSet::new(),
        };
        // Do not publish a monitor that may be receiving the entire desktop. On error the
        // constructed router restores streams and unloads the module before we retry.
        if get_default_sink().as_deref() == Some(APP_AUDIO_SINK_NAME) {
            let prev = prev_default
                .filter(|s| s != APP_AUDIO_SINK_NAME)
                .ok_or_else(|| anyhow::anyhow!("no previous desktop audio sink"))?;
            run_cmd("pactl", &["set-default-sink", &prev])?;
            anyhow::ensure!(
                get_default_sink().as_ref() == Some(&prev),
                "could not restore desktop output"
            );
            log::info!("Restored host default audio sink to '{prev}'");
        }
        router.streams.lease.persist(&router.lease_path)?;
        log::info!("Created isolated app audio sink '{APP_AUDIO_SINK_NAME}' (module_id={module_id})");
        Ok(router)
    }

    // Only a successful query can tell us that a sink or a stream has disappeared.
    fn sync(&mut self, target_pids: &HashSet<u32>) -> anyhow::Result<bool> {
        let sinks = list_pactl_sinks()?;
        let Some((&app_sink_idx, _)) = sinks.iter().find(|(_, name)| name.as_str() == APP_AUDIO_SINK_NAME) else {
            return Ok(false);
        };
        let default = get_default_sink().ok_or_else(|| anyhow::anyhow!("could not verify default sink"))?;
        anyhow::ensure!(
            default != APP_AUDIO_SINK_NAME,
            "isolated sink became the default output"
        );
        let previous_count = self.streams.lease.original_sinks.len();
        let sink_inputs = self.streams.refresh_inputs(list_pactl_sink_inputs())?;
        if self.streams.lease.original_sinks.len() != previous_count {
            self.streams.lease.persist(&self.lease_path)?;
        }
        if self.last_checked.elapsed() >= Duration::from_secs(5) || self.last_target_pids != *target_pids {
            self.streams.checked_non_matching.clear();
            self.last_checked = Instant::now();
            self.last_target_pids.clone_from(target_pids);
        }
        if target_pids.is_empty() {
            return Ok(true);
        }
        let needs_pw_dump = sink_inputs.iter().any(|si| {
            !si.is_virtual && si.sink != app_sink_idx && !self.streams.checked_non_matching.contains(&si.index)
        });
        if !needs_pw_dump {
            return Ok(true);
        }
        // Never mark a stream as unmatched based on a failed or malformed dump.
        let pw_nodes = parse_pw_dump_audio_nodes(&run_cmd("pw-dump", &[])?)?;
        let matched = match_app_audio_streams(&sink_inputs, &pw_nodes, Some(app_sink_idx), target_pids);
        let matched_indices: HashSet<u32> = matched.iter().map(|(idx, _, _)| *idx).collect();
        for (idx, pid, app_name) in matched {
            if let Some(input) = sink_inputs.iter().find(|si| si.index == idx)
                && let Some(name) = sinks.get(&input.sink)
            {
                // A failed or interrupted move can still have reached the audio server.
                // Keep the saved route and only move once it is on disk.
                self.streams
                    .lease
                    .original_sinks
                    .insert(idx, OriginalSink::new(input, name));
                self.streams.lease.persist(&self.lease_path)?;
                if move_sink_input(idx, APP_AUDIO_SINK_NAME) {
                    log::info!(
                        "Isolated audio stream '{app_name}' (sink-input {idx}, pid={pid}) -> {APP_AUDIO_SINK_NAME}"
                    );
                    self.streams.checked_non_matching.remove(&idx);
                }
            }
        }
        for si in &sink_inputs {
            if !si.is_virtual && si.sink != app_sink_idx && !matched_indices.contains(&si.index) {
                self.streams.checked_non_matching.insert(si.index);
            }
        }
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
impl RoutedStreams {
    fn refresh_inputs(&mut self, query: anyhow::Result<Vec<PactlSinkInput>>) -> anyhow::Result<Vec<PactlSinkInput>> {
        let sink_inputs = query?;
        let live_indices: HashSet<u32> = sink_inputs.iter().map(|si| si.index).collect();
        self.lease.original_sinks.retain(|idx, original| {
            sink_inputs
                .iter()
                .any(|input| input.index == *idx && original.matches(input))
        });
        self.checked_non_matching.retain(|idx| live_indices.contains(idx));
        Ok(sink_inputs)
    }
}

#[cfg(target_os = "linux")]
impl Drop for AppAudioRouter {
    fn drop(&mut self) {
        let lease = &self.streams.lease;
        if let Err(e) =
            cleanup_module(self.pactl, lease.module_id, Some(lease)).and_then(|()| remove_audio_lease(&self.lease_path))
        {
            log::warn!("Isolated audio cleanup failed: {e:#}");
        }
    }
}

#[cfg(target_os = "linux")]
fn ov_str(map: &HashMap<String, zbus::zvariant::OwnedValue>, key: &str) -> String {
    use zbus::zvariant::Value;
    match map.get(key).map(|v| &**v) {
        Some(Value::Str(s)) => s.to_string(),
        _ => String::new(),
    }
}

#[cfg(target_os = "linux")]
fn ov_bool(map: &HashMap<String, zbus::zvariant::OwnedValue>, key: &str) -> bool {
    use zbus::zvariant::Value;
    matches!(map.get(key).map(|v| &**v), Some(Value::Bool(true)))
}

#[cfg(target_os = "linux")]
fn ov_i32(map: &HashMap<String, zbus::zvariant::OwnedValue>, key: &str) -> Option<i32> {
    use zbus::zvariant::Value;
    match map.get(key).map(|v| &**v)? {
        Value::I32(n) => Some(*n),
        Value::U32(n) => i32::try_from(*n).ok(),
        Value::I64(n) => i32::try_from(*n).ok(),
        Value::U64(n) => i32::try_from(*n).ok(),
        Value::F64(f) => Some(f.round() as i32),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
async fn list_kwin_windows_async(conn: &zbus::Connection) -> anyhow::Result<Vec<KwinWindow>> {
    use zbus::zvariant::OwnedValue;
    type RunnerMatch = (String, String, String, i32, f64, HashMap<String, OwnedValue>);

    let runner = tokio::time::timeout(
        Duration::from_millis(800),
        zbus::Proxy::new(conn, "org.kde.KWin", "/WindowsRunner", "org.kde.krunner1"),
    )
    .await??;
    let matches: Vec<RunnerMatch> = tokio::time::timeout(
        Duration::from_millis(800),
        runner.call("Match", &("",)),
    )
    .await??;

    let kwin = tokio::time::timeout(
        Duration::from_millis(800),
        zbus::Proxy::new(conn, "org.kde.KWin", "/KWin", "org.kde.KWin"),
    )
    .await??;

    let mut seen = HashSet::new();
    let mut windows = Vec::with_capacity(matches.len());
    for (match_id, _, _, _, _, _) in matches {
        let Some(uuid) = parse_runner_match_uuid(&match_id).map(str::to_owned) else {
            continue;
        };
        if !seen.insert(uuid.clone()) {
            continue;
        }
        let info: HashMap<String, OwnedValue> = match tokio::time::timeout(
            Duration::from_millis(400),
            kwin.call("getWindowInfo", &(uuid.as_str(),)),
        )
        .await
        {
            Ok(Ok(info)) => info,
            _ => continue,
        };
        let x = ov_i32(&info, "x").unwrap_or(0);
        let y = ov_i32(&info, "y").unwrap_or(0);
        let w = ov_i32(&info, "width").unwrap_or(0);
        let h = ov_i32(&info, "height").unwrap_or(0);
        let pid = ov_i32(&info, "pid").and_then(|p| u32::try_from(p).ok()).unwrap_or(0);
        let parsed_uuid = {
            let u = ov_str(&info, "uuid");
            if u.is_empty() { uuid } else { u }
        };
        windows.push(KwinWindow {
            uuid: parsed_uuid,
            pid,
            caption: ov_str(&info, "caption"),
            resource_class: ov_str(&info, "resourceClass"),
            resource_name: ov_str(&info, "resourceName"),
            desktop_file: ov_str(&info, "desktopFile"),
            rect: [x, y, w, h],
            fullscreen: ov_bool(&info, "fullscreen"),
            minimized: ov_bool(&info, "minimized"),
            skip_taskbar: ov_bool(&info, "skipTaskbar"),
            has_transient_parent: ov_bool(&info, "hasTransientParent"),
            exclude_from_capture: ov_bool(&info, "excludeFromCapture"),
            win_type: ov_i32(&info, "type").unwrap_or(0),
        });
    }
    Ok(windows)
}

/// Lists live compositor windows on KDE Plasma 6 via KWin D-Bus (`WindowsRunner` + `getWindowInfo`).
#[cfg(all(test, target_os = "linux"))]
pub fn list_kwin_windows() -> anyhow::Result<Vec<KwinWindow>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let conn = tokio::time::timeout(Duration::from_millis(800), zbus::Connection::session())
            .await??;
        list_kwin_windows_async(&conn).await
    })
}

#[cfg(target_os = "linux")]
struct WindowCapture {
    win: KwinWindow,
    desktop: Option<[i32; 4]>,
    capture: crate::kwin_capture::KwinCapture,
}

#[cfg(target_os = "linux")]
async fn raise_window(conn: &zbus::Connection, uuid: &str) -> anyhow::Result<()> {
    tokio::time::timeout(
        Duration::from_millis(400),
        conn.call_method(
            Some("org.kde.KWin"),
            "/WindowsRunner",
            Some("org.kde.krunner1"),
            "Run",
            &(format!("0_{uuid}"), ""),
        ),
    )
    .await??;
    Ok(())
}

#[cfg(target_os = "linux")]
fn poll_window(
    rt: &tokio::runtime::Runtime,
    conn: &mut Option<zbus::Connection>,
    active: &mut Option<WindowCapture>,
    app: &AppLaunchInfo,
    processes: &mut crate::steam::AppProcesses,
    events: &mpsc::Sender<IsolatedAppEvent>,
) {
    use crate::kwin_capture::{CaptureTarget, desktop_bounds, open_kwin_screencast};
    let closed_uuid =
        if active.as_ref().is_some_and(|w| w.capture.is_closed()) { active.take().map(|w| w.win.uuid) } else { None };
    if conn.is_none() {
        *conn = rt
            .block_on(async { tokio::time::timeout(Duration::from_millis(300), zbus::Connection::session()).await })
            .ok()
            .and_then(Result::ok);
    }
    let windows = conn.as_ref().and_then(|c| match rt.block_on(list_kwin_windows_async(c)) {
        Ok(w) => Some(w),
        Err(e) => {
            log::debug!("KWin window query failed: {e:#}");
            None
        }
    });
    if let Some(windows) = windows {
        let current = active.as_ref().and_then(|cur| windows.iter().find(|w| w.uuid == cur.win.uuid));
        let current_rank = current.and_then(|w| window_match_rank(w, app, &processes.pids, &processes.paths));
        let best = pick_best_window(&windows, app, &processes.pids, &processes.paths);
        if let Some((win, rank)) = best
            && closed_uuid.as_deref() != Some(&win.uuid)
            && current.is_none_or(|w| w.uuid != win.uuid)
            && current_rank.is_none_or(|r| rank > r)
        {
            let title = if win.caption.is_empty() { app.name.clone() } else { win.caption.clone() };
            let target = CaptureTarget::Window { uuid: win.uuid.clone(), title: title.clone() };
            match open_kwin_screencast(&target) {
                Ok(capture) => {
                    let node_id = capture.node_id;
                    let desktop = desktop_bounds();
                    *active = Some(WindowCapture { win: win.clone(), desktop, capture });
                    let _ = events.send(IsolatedAppEvent::Attached { node_id, title, rect: win.rect, desktop });
                    if rank.tier >= 2 {
                        processes.include_window(win.pid);
                    }
                    if let Some(c) = conn.as_ref()
                        && let Err(e) = rt.block_on(raise_window(c, &win.uuid))
                    {
                        log::debug!("Could not activate KWin window: {e:#}");
                    }
                    return;
                }
                Err(e) => log::warn!("Could not open KWin screencast for '{title}': {e:#}"),
            }
        }
        if let Some(cur) = active
            && let Some(updated) = windows.iter().find(|w| w.uuid == cur.win.uuid)
        {
            let desktop = desktop_bounds();
            if updated.rect != cur.win.rect || desktop != cur.desktop {
                let _ = events.send(IsolatedAppEvent::Moved { rect: updated.rect, desktop });
                cur.desktop = desktop;
            }
            cur.win.clone_from(updated);
            if window_match_rank(updated, app, &processes.pids, &processes.paths).is_some_and(|r| r.tier >= 2) {
                processes.include_window(updated.pid);
            }
        }
    } else {
        *conn = None;
    }
    if closed_uuid.is_some() && active.is_none() {
        let _ = events.send(IsolatedAppEvent::Closed { app_name: app.name.clone() });
    }
}

#[cfg(target_os = "linux")]
fn watch_app(
    app: AppLaunchInfo,
    isolate_video: bool,
    isolate_audio: bool,
    events: mpsc::Sender<IsolatedAppEvent>,
    stop: Arc<AtomicBool>,
) {
    if !isolate_video && !isolate_audio {
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok();
    let mut conn = None;
    let mut active = None;
    let mut router: Option<AppAudioRouter> = None;
    let mut audio_ready = None;
    let mut next_audio = Instant::now();
    let mut retry = Duration::from_millis(500);
    while !stop.load(Ordering::Relaxed) {
        let cycle_start = Instant::now();
        let mut processes = crate::steam::collect_app_pids(&app);
        if isolate_video && let Some(ref rt) = rt {
            poll_window(rt, &mut conn, &mut active, &app, &mut processes, &events);
        }
        if isolate_audio && Instant::now() >= next_audio && !stop.load(Ordering::Relaxed) {
            let result = match &mut router {
                Some(r) => r.sync(&processes.pids),
                None => AppAudioRouter::start().and_then(|r| router.insert(r).sync(&processes.pids)),
            };
            let ready = matches!(result, Ok(true));
            if audio_ready != Some(ready) {
                audio_ready = Some(ready);
                let _ = events.send(if ready {
                    IsolatedAppEvent::AudioReady(APP_AUDIO_MONITOR_NAME.into())
                } else {
                    IsolatedAppEvent::AudioUnavailable
                });
            }
            if ready {
                retry = Duration::from_millis(500);
            } else {
                if let Err(e) = result {
                    log::warn!("Isolated audio unavailable, retrying: {e:#}");
                } else {
                    router = None; // Confirmed missing, e.g. PipeWire restarted.
                }
                next_audio = Instant::now() + retry;
                retry = (retry * 2).min(Duration::from_secs(8));
            }
        }
        std::thread::park_timeout(Duration::from_millis(450).saturating_sub(cycle_start.elapsed()));
    }
}

/// Every attachment, including a late first one, goes through the same persistent receiver.
#[cfg(target_os = "linux")]
pub struct IsolatedAppController {
    isolates_video: bool,
    event_rx: mpsc::Receiver<IsolatedAppEvent>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl IsolatedAppController {
    pub fn start(app: AppLaunchInfo, isolate_video: bool, isolate_audio: bool) -> Self {
        Self::spawn(isolate_video, move |tx, stop| watch_app(app, isolate_video, isolate_audio, tx, stop))
    }

    fn spawn(
        isolates_video: bool,
        worker: impl FnOnce(mpsc::Sender<IsolatedAppEvent>, Arc<AtomicBool>) + Send + 'static,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stop_flag);
        let handle = std::thread::Builder::new()
            .name("ds-app-iso".into())
            .spawn(move || worker(event_tx, stop))
            .map_err(|e| log::warn!("Could not spawn isolated app watcher: {e}"))
            .ok();
        // Keep the desktop hidden even if the worker could not be started.
        Self { isolates_video, event_rx, stop_flag, handle }
    }

    pub fn isolates_video(&self) -> bool {
        self.isolates_video
    }

    pub fn try_recv(&self) -> Option<IsolatedAppEvent> {
        self.event_rx.try_recv().ok()
    }
}

#[cfg(target_os = "linux")]
impl Drop for IsolatedAppController {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            // Also cover negotiation failures before an ActiveSession exists.
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || {
                    let _ = h.join();
                });
            } else {
                let _ = h.join();
            }
        }
    }
}

/// Graceful non-Linux fallback (Windows streams the full desktop until per-window DXGI/WASAPI
/// process capture is implemented).
#[cfg(not(target_os = "linux"))]
pub struct IsolatedAppController {
    event_rx: mpsc::Receiver<IsolatedAppEvent>,
}

#[cfg(not(target_os = "linux"))]
impl IsolatedAppController {
    pub fn start(app: AppLaunchInfo, _isolate_video: bool, _isolate_audio: bool) -> Self {
        log::info!(
            "Per-app window/audio isolation is Linux/KDE-only right now; streaming desktop for '{}'",
            app.name
        );
        let (_tx, event_rx) = mpsc::channel();
        Self { event_rx }
    }

    pub fn isolates_video(&self) -> bool {
        false
    }

    pub fn try_recv(&self) -> Option<IsolatedAppEvent> {
        self.event_rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_win(uuid: &str, pid: u32, caption: &str, class: &str, w: i32, h: i32) -> KwinWindow {
        KwinWindow {
            uuid: uuid.into(),
            pid,
            caption: caption.into(),
            resource_class: class.into(),
            resource_name: String::new(),
            desktop_file: String::new(),
            rect: [0, 0, w, h],
            fullscreen: false,
            minimized: false,
            skip_taskbar: false,
            has_transient_parent: false,
            exclude_from_capture: false,
            win_type: 0,
        }
    }

    #[test]
    fn parses_windows_runner_match_uuid() {
        assert_eq!(
            parse_runner_match_uuid("0_{8812e412-2c30-4002-8be8-6c47fdf470b6}"),
            Some("{8812e412-2c30-4002-8be8-6c47fdf470b6}")
        );
        assert_eq!(
            parse_runner_match_uuid("{abcd-1234}"),
            Some("{abcd-1234}")
        );
        assert_eq!(parse_runner_match_uuid("not-a-uuid"), None);
        assert_eq!(parse_runner_match_uuid("0_{}"), None);
    }

    #[test]
    fn picks_best_game_window_and_upgrades_splash_to_fullscreen() {
        let app = AppLaunchInfo {
            app_id: 730,
            name: "Counter-Strike 2".into(),
            is_non_steam: false,
            install_dir: Some(PathBuf::from("/home/pc/.local/share/Steam/steamapps/common/Counter-Strike Global Offensive")),
            exe_hint: None,
        };
        let pids: HashSet<u32> = [500, 501].into_iter().collect();
        let proc_paths = HashMap::new();

        let steam_ui = sample_win("{steam}", 100, "Counter-Strike 2", "steam", 1920, 1080);
        let mut browser = sample_win("{browser}", 200, "Counter-Strike 2 - YouTube", "one.ablaze.floorp", 1920, 1080);
        browser.desktop_file = "one.ablaze.floorp".into();
        let tiny = sample_win("{tiny}", 500, "Counter-Strike 2", "steam_app_730", 64, 64);
        let splash = sample_win("{splash}", 500, "Launcher", "steam_app_730", 640, 360);
        let mut main_game = sample_win("{game}", 501, "Counter-Strike 2", "steam_app_730", 1920, 1080);
        main_game.fullscreen = true;
        let mut hidden = sample_win("{hidden}", 501, "Hidden", "steam_app_730", 1920, 1080);
        hidden.skip_taskbar = true;

        let wins = [steam_ui, browser, tiny, splash, hidden, main_game];
        let (best, rank) = pick_best_window(&wins, &app, &pids, &proc_paths).unwrap();
        assert_eq!(best.uuid, "{game}");
        assert_eq!(rank.tier, 4);
        assert!(rank.fullscreen);
        let mut minimized = wins.clone();
        minimized[5].minimized = true;
        assert_eq!(pick_best_window(&minimized, &app, &pids, &proc_paths).unwrap().0.uuid, "{splash}");

        // Browser tab matching the game title must never be captured.
        let browser_only = [
            sample_win("{b}", 200, "Counter-Strike 2 trailer - Floorp", "one.ablaze.floorp", 1920, 1080),
            sample_win("{t}", 201, "Counter-Strike 2", "org.kde.konsole", 1200, 800),
        ];
        assert!(pick_best_window(&browser_only, &app, &HashSet::new(), &proc_paths).is_none());

        // Non-Steam shortcut matched by PID and exe/install_dir path.
        let shortcut = AppLaunchInfo {
            app_id: 4_094_547_177,
            name: "Grand Theft Auto VI".into(),
            is_non_steam: true,
            install_dir: Some(PathBuf::from("/games/GTAVI")),
            exe_hint: Some(PathBuf::from("/games/GTAVI/GTAVI.exe")),
        };
        let mut path_map = HashMap::new();
        path_map.insert(777, "/games/GTAVI/GTAVI.exe".to_string());
        let sc_wins = [
            sample_win("{sc1}", 777, "Rockstar", "gta.exe", 1280, 720),
            sample_win("{own}", 888, "Grand Theft Auto VI", "streamdeck-client", 1280, 800),
        ];
        let (best_sc, rank_sc) = pick_best_window(&sc_wins, &shortcut, &HashSet::new(), &path_map).unwrap();
        assert_eq!(best_sc.uuid, "{sc1}");
        assert_eq!(rank_sc.tier, 2);
    }

    #[test]
    fn resolves_pipewire_sec_pid_for_flatpak_and_skips_virtual_loopbacks() {
        let pw_dump = r#"[
            {"id": 10, "type": "PipeWire:Interface:Client", "info": {"props": {"pipewire.sec.pid": 2810}}},
            {"id": 11, "type": "PipeWire:Interface:Client", "info": {"props": {"pipewire.sec.pid": 5555}}},
            {"id": 40, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Stream/Output/Audio", "object.serial": 100, "client.id": 10, "application.name": "Floorp", "application.process.id": "2"}}},
            {"id": 41, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Stream/Output/Audio", "object.serial": 101, "client.id": 11, "application.name": "MyGame"}}},
            {"id": 42, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Stream/Output/Audio", "object.serial": 39, "node.virtual": "true", "node.name": "cc_game.out"}}}
        ]"#;
        let nodes = parse_pw_dump_audio_nodes(pw_dump).unwrap();
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0].client_pid, Some(2810));
        assert_eq!(nodes[1].client_pid, Some(5555));
        assert!(nodes[2].is_virtual);

        let pactl_si = r#"[
            {"index": 100, "sink": 52, "properties": {"object.id": "40", "application.name": "Floorp", "application.process.id": "2"}},
            {"index": 101, "sink": 52, "properties": {"object.id": "41", "application.name": "MyGame"}},
            {"index": 102, "sink": 99, "properties": {"object.id": "41", "application.name": "MyGame"}},
            {"index": 39, "sink": 52, "properties": {"object.id": "42", "node.virtual": "true", "node.name": "cc_game.out"}}
        ]"#;
        let sis = parse_pactl_sink_inputs(pactl_si).unwrap();
        let target: HashSet<u32> = [5555].into_iter().collect();
        let matched = match_app_audio_streams(&sis, &nodes, Some(99), &target);
        assert_eq!(matched, vec![(101, 5555, "MyGame".to_string())]);
    }

    #[test]
    fn matches_only_exact_app_audio_sink_module_argument() {
        assert!(argument_matches_app_sink("sink_name=streamdeck_app_audio sink_properties=foo"));
        assert!(!argument_matches_app_sink("sink_name=streamdeck_app_audio_other"));
        let modules = "536870916\tmodule-null-sink\tsink_name=streamdeck_app_audio sink_properties=foo\t\n\
                       536870917\tmodule-null-sink\tsink_name=streamdeck_app_audio_other\t\n";
        assert_eq!(parse_app_modules(modules).unwrap(), [536870916]);
        assert!(parse_app_modules("invalid\tmodule-null-sink\tsink_name=streamdeck_app_audio").is_err());
        assert!(parse_app_modules("1\tlibpipewire-module-rt\t{\n    nice.level = 0\n}\t").unwrap().is_empty());
    }

    #[test]
    fn parses_pactl_sinks_map() {
        let json = r#"[{"index": 52, "name": "hd560s_music"}, {"index": 99, "name": "streamdeck_app_audio"}]"#;
        let sinks = parse_pactl_sinks(json).unwrap();
        assert_eq!(sinks.get(&52).map(String::as_str), Some("hd560s_music"));
        assert_eq!(sinks.get(&99).map(String::as_str), Some("streamdeck_app_audio"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn late_first_attachment_survives_empty_initial_poll() {
        let (go, wait) = mpsc::channel();
        let ctrl = IsolatedAppController::spawn(true, move |events, _| {
            wait.recv().unwrap();
            events
                .send(IsolatedAppEvent::Attached {
                    node_id: 123,
                    title: "Game".into(),
                    rect: [0, 0, 640, 480],
                    desktop: None,
                })
                .unwrap();
        });
        assert!(ctrl.try_recv().is_none());
        go.send(()).unwrap();
        assert!(matches!(
            ctrl.event_rx.recv_timeout(Duration::from_secs(2)),
            Ok(IsolatedAppEvent::Attached { node_id: 123, .. })
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn router_preserves_original_sinks_until_a_successful_query() {
        let mut streams = RoutedStreams::default();
        let input = PactlSinkInput {
            index: 22,
            sink: 1,
            object_id: None,
            process_id: None,
            app_name: "Game".into(),
            is_virtual: false,
        };
        streams
            .lease
            .original_sinks
            .insert(22, OriginalSink::new(&input, "speakers"));
        streams.checked_non_matching.insert(99);
        for query in [
            Err(anyhow::anyhow!("timeout")),
            parse_pactl_sink_inputs("broken"),
            parse_pactl_sink_inputs("[{}]"),
        ] {
            assert!(streams.refresh_inputs(query).is_err());
            assert_eq!(streams.lease.original_sinks[&22].name, "speakers");
            assert!(streams.checked_non_matching.contains(&99));
        }
        streams.refresh_inputs(parse_pactl_sink_inputs("[]")).unwrap();
        assert!(streams.lease.original_sinks.is_empty());
        assert!(streams.checked_non_matching.is_empty());
    }

    #[cfg(target_os = "linux")]
    fn test_audio_lease(test: &str) -> (PathBuf, AudioLease) {
        let directory = std::env::temp_dir().join(format!("ds-audio-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let path = directory.join("isolated-audio-lease.json");
        let lease = AudioLease {
            module_id: 123,
            original_sinks: [(
                22,
                OriginalSink {
                    object_id: Some(41),
                    process_id: Some(5555),
                    app_name: "Game".into(),
                    name: "headphones".into(),
                },
            )]
            .into(),
        };
        lease.persist(&path).unwrap();
        (path, lease)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn persists_private_audio_lease() {
        use std::os::unix::fs::PermissionsExt;
        let (path, lease) = test_audio_lease("persist");
        let saved: AudioLease = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.module_id, lease.module_id);
        assert_eq!(saved.original_sinks, lease.original_sinks);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[derive(Default)]
    struct TestPulse {
        game_restored: bool,
        unloaded: bool,
    }

    #[cfg(target_os = "linux")]
    thread_local! {
        static TEST_PULSE: std::cell::RefCell<TestPulse> = Default::default();
    }

    #[cfg(target_os = "linux")]
    fn test_pactl(args: &[&str]) -> anyhow::Result<String> {
        TEST_PULSE.with(|state| {
            let mut state = state.borrow_mut();
            let output = match args {
                ["list", "short", "modules"] if state.unloaded => "",
                ["list", "short", "modules"] => {
                    "123	module-null-sink	sink_name=streamdeck_app_audio
"
                }
                ["-f", "json", "list", "sinks"] => {
                    r#"[
                    {"index": 1, "name": "speakers"},
                    {"index": 2, "name": "headphones"},
                    {"index": 3, "name": "streamdeck_app_audio"}
                ]"#
                }
                ["get-default-sink"] => "speakers",
                ["-f", "json", "list", "sink-inputs"] => {
                    let game_sink = if state.game_restored { 2 } else { 3 };
                    return Ok(serde_json::json!([
                        {"index": 22, "sink": game_sink, "properties": {
                            "object.id": 41, "application.process.id": 5555, "application.name": "Game"
                        }},
                        {"index": 33, "sink": 1, "properties": {"application.name": "Browser"}}
                    ])
                    .to_string());
                }
                ["move-sink-input", "22", "headphones"] => {
                    state.game_restored = true;
                    ""
                }
                ["unload-module", "123"] => {
                    assert!(state.game_restored);
                    state.unloaded = true;
                    ""
                }
                _ => panic!("unexpected pactl command: {args:?}"),
            };
            Ok(output.into())
        })
    }

    #[cfg(target_os = "linux")]
    fn assert_audio_cleaned(path: &Path) {
        TEST_PULSE.with(|state| {
            let state = state.borrow();
            assert!(state.game_restored);
            assert!(state.unloaded);
        });
        assert!(!path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn crash_recovery_restores_non_default_sink_from_lease() {
        let (path, _) = test_audio_lease("recover");
        cleanup_stale_locked(&path, test_pactl).unwrap();
        assert_audio_cleaned(&path);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn router_drop_removes_audio_lease() {
        let (path, lease) = test_audio_lease("drop");
        let router = AppAudioRouter {
            _lease: SINK_LOCK.lock().unwrap(),
            lease_path: path.clone(),
            pactl: test_pactl,
            last_checked: Instant::now(),
            streams: RoutedStreams {
                lease,
                ..RoutedStreams::default()
            },
            last_target_pids: HashSet::new(),
        };
        drop(router);
        assert_audio_cleaned(&path);
    }

    /// Live non-destructive check against this PC's KWin Wayland compositor and PipeWire server.
    /// Run with `cargo test -p streamdeck-host -- --ignored --nocapture live_kwin_window_and_audio_sink_smoke`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn live_kwin_window_and_audio_sink_smoke() {
        let windows = list_kwin_windows().expect("KWin window list");
        assert!(!windows.is_empty(), "expected at least one open window");
        let pick = windows
            .iter()
            .find(|w| !is_disqualified_window(w) && w.pid > 0)
            .expect("expected a capturable normal window");
        println!(
            "Picked live window: uuid={} pid={} rect={:?} class={:?}",
            pick.uuid, pick.pid, pick.rect, pick.resource_class
        );
        let cap = crate::kwin_capture::open_kwin_screencast(
            &crate::kwin_capture::CaptureTarget::Window {
                uuid: pick.uuid.clone(),
                title: pick.caption.clone(),
            },
        )
        .expect("zero-popup KWin window screencast");
        assert!(cap.node_id > 0, "expected valid PipeWire node_id");
        println!("Opened live window PipeWire node_id={}", cap.node_id);
        let bounds = crate::kwin_capture::desktop_bounds();
        assert!(bounds.is_some(), "expected desktop bounds from zxdg_output_manager_v1");
        println!("Desktop bounds={bounds:?}");

        gstreamer::init().expect("gst init");
        let (ftx, frx) = crate::video::frame_channel();
        let fid = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1));
        let abr = std::sync::Arc::new(std::sync::Mutex::new(
            streamdeck_proto::abr::AbrController::new(8_000, 2_500, 20_000, 60),
        ));
        let mut venc = crate::video::VideoEncoder::start(
            &crate::video::VideoSource::PipeWireNode(cap.node_id),
            streamdeck_proto::packet::VideoCodec::Hevc10,
            1280,
            800,
            60,
            8_000,
            ftx,
            fid,
            abr,
        )
        .and_then(crate::video::VideoEncoder::check_main10_startup)
        .expect("VideoEncoder with vapostproc add-borders=true on window PipeWire node");
        venc.request_keyframe();
        let frame = frx
            .recv_timeout(Duration::from_secs(3))
            .expect("encoded frame from live KWin window");
        println!(
            "Encoded live window frame: id={} bytes={} key={}",
            frame.frame_id,
            frame.data.len(),
            frame.is_keyframe
        );
        drop(venc);
        drop(cap);

        let before_default = get_default_sink();
        println!("Default sink before: {before_default:?}");
        let mut router = AppAudioRouter::start().expect("create isolated null sink");
        assert!(router.sync(&HashSet::new()).expect("query isolated sink and streams"));
        let during_default = get_default_sink();
        assert_eq!(
            during_default, before_default,
            "default sink must stay unchanged while isolated sink exists"
        );
        let sinks_during = list_pactl_sinks().unwrap();
        assert!(
            sinks_during.values().any(|n| n == APP_AUDIO_SINK_NAME),
            "expected streamdeck_app_audio sink to exist"
        );
        let atx = crate::audio::AudioQueue::new(Instant::now());
        let aenc = crate::audio::AudioEncoder::start_pinned_monitor(APP_AUDIO_MONITOR_NAME, atx)
            .expect("AudioEncoder pinned to streamdeck_app_audio.monitor");
        std::thread::sleep(Duration::from_millis(250));
        assert!(!aenc.needs_restart(), "pinned isolated monitor must stay healthy");
        drop(aenc);
        drop(router);
        let sinks_after = list_pactl_sinks().unwrap();
        assert!(
            !sinks_after.values().any(|n| n == APP_AUDIO_SINK_NAME),
            "expected streamdeck_app_audio sink to be unloaded on Drop"
        );
        assert_eq!(get_default_sink(), before_default);
        println!("Isolated window capture (HEVC10 1280x800 add-borders) + isolated audio sink verified cleanly.");
    }
}
