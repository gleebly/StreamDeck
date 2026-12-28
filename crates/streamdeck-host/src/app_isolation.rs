use crate::steam::AppLaunchInfo;
#[cfg(any(target_os = "linux", test))]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::sync::{
    Arc,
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
    pub fullscreen: bool,
    pub non_transient: bool,
    pub non_minimized: bool,
    pub area: i64,
}

/// Events emitted by [`IsolatedAppController`] to the host main loop.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone)]
pub enum IsolatedAppEvent {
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

/// Picks the strongest matching window for `app` (preferring exact class/PID match, fullscreen,
/// non-transient, non-minimized, largest area).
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
pub fn parse_pw_dump_audio_nodes(json: &str) -> Vec<PwAudioNode> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json)
    else {
        return Vec::new();
    };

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
    out
}

/// Parses `pactl -f json list sink-inputs`.
#[cfg(any(target_os = "linux", test))]
pub fn parse_pactl_sink_inputs(json: &str) -> Vec<PactlSinkInput> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(index) = json_u32(item.get("index")) else {
            continue;
        };
        let Some(sink) = json_u32(item.get("sink")) else {
            continue;
        };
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
    out
}

/// Parses `pactl -f json list sinks` into `sink_index -> sink_name`.
#[cfg(any(target_os = "linux", test))]
pub fn parse_pactl_sinks(json: &str) -> HashMap<u32, String> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json)
    else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for item in items {
        if let (Some(idx), Some(name)) = (
            json_u32(item.get("index")),
            item.get("name").and_then(|v| v.as_str()),
        ) {
            out.insert(idx, name.to_string());
        }
    }
    out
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
fn run_cmd(prog: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(prog)
        .args(args)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_PRELOAD")
        .output()
}

#[cfg(target_os = "linux")]
fn get_default_sink() -> Option<String> {
    let out = run_cmd("pactl", &["get-default-sink"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

#[cfg(target_os = "linux")]
fn list_pactl_sinks() -> HashMap<u32, String> {
    run_cmd("pactl", &["-f", "json", "list", "sinks"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_pactl_sinks(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn list_pactl_sink_inputs() -> Vec<PactlSinkInput> {
    run_cmd("pactl", &["-f", "json", "list", "sink-inputs"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_pactl_sink_inputs(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn move_sink_input(index: u32, sink_name: &str) -> bool {
    let idx_str = index.to_string();
    run_cmd("pactl", &["move-sink-input", &idx_str, sink_name])
        .is_ok_and(|o| o.status.success())
}

/// Restores any orphaned streams from `streamdeck_app_audio` and unloads any stale isolated null
/// sink module left behind by an earlier crash.
#[cfg(target_os = "linux")]
pub fn cleanup_stale_app_sinks() {
    let Ok(out) = run_cmd("pactl", &["-f", "json", "list", "modules"]) else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let Ok(serde_json::Value::Array(modules)) =
        serde_json::from_slice::<serde_json::Value>(&out.stdout)
    else {
        return;
    };
    let stale_ids: Vec<u32> = modules
        .iter()
        .filter(|m| {
            m.get("name").and_then(|v| v.as_str()) == Some("module-null-sink")
                && m.get("argument")
                    .and_then(|v| v.as_str())
                    .is_some_and(argument_matches_app_sink)
        })
        .filter_map(|m| json_u32(m.get("index")))
        .collect();
    if stale_ids.is_empty() {
        return;
    }

    let sinks = list_pactl_sinks();
    let app_sink_idx = sinks
        .iter()
        .find(|(_, name)| name.as_str() == APP_AUDIO_SINK_NAME)
        .map(|(&idx, _)| idx);
    let fallback_sink = get_default_sink()
        .filter(|d| d != APP_AUDIO_SINK_NAME)
        .or_else(|| {
            sinks
                .values()
                .find(|name| name.as_str() != APP_AUDIO_SINK_NAME)
                .cloned()
        });
    if let (Some(app_idx), Some(dest)) = (app_sink_idx, fallback_sink.as_deref()) {
        for si in list_pactl_sink_inputs() {
            if si.sink == app_idx {
                let _ = move_sink_input(si.index, dest);
            }
        }
    }
    for mod_id in stale_ids {
        let id_str = mod_id.to_string();
        let _ = run_cmd("pactl", &["unload-module", &id_str]);
        log::info!("Cleaned up stale isolated audio sink module {mod_id}");
    }
}

/// Manages a temporary per-session null sink (`streamdeck_app_audio`) and moves only the selected
/// app's PipeWire playback streams onto it, restoring everything cleanly on drop.
#[cfg(target_os = "linux")]
pub struct AppAudioRouter {
    module_id: u32,
    original_sinks: HashMap<u32, String>,
    checked_non_matching: HashSet<u32>,
    last_target_pids: HashSet<u32>,
}

#[cfg(target_os = "linux")]
impl AppAudioRouter {
    pub fn start() -> anyhow::Result<Self> {
        cleanup_stale_app_sinks();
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
        )
        .map_err(|e| anyhow::anyhow!("Failed to run pactl for isolated audio sink: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("pactl load-module module-null-sink failed: {}", err.trim());
        }
        let module_id = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u32>()
            .map_err(|e| anyhow::anyhow!("Unexpected pactl module id output: {e}"))?;

        // Never let WirePlumber silently switch the host's default audio output to our null sink.
        if let Some(ref prev) = prev_default
            && prev != APP_AUDIO_SINK_NAME
            && get_default_sink().as_deref() == Some(APP_AUDIO_SINK_NAME)
        {
            log::info!("Restoring host default audio sink to '{prev}' after creating isolated sink");
            let _ = run_cmd("pactl", &["set-default-sink", prev]);
        }

        log::info!(
            "Created isolated app audio sink '{APP_AUDIO_SINK_NAME}' (module_id={module_id})"
        );
        Ok(Self {
            module_id,
            original_sinks: HashMap::new(),
            checked_non_matching: HashSet::new(),
            last_target_pids: HashSet::new(),
        })
    }

    pub fn sync(&mut self, target_pids: &HashSet<u32>) {
        // Re-evaluate previously unchecked/unmatched streams whenever a new game PID appears.
        if target_pids.iter().any(|pid| !self.last_target_pids.contains(pid)) {
            self.checked_non_matching.clear();
        }
        self.last_target_pids.clone_from(target_pids);

        let sinks = list_pactl_sinks();
        let Some((&app_sink_idx, _)) = sinks
            .iter()
            .find(|(_, name)| name.as_str() == APP_AUDIO_SINK_NAME)
        else {
            return;
        };
        let sink_inputs = list_pactl_sink_inputs();
        let live_indices: HashSet<u32> = sink_inputs.iter().map(|si| si.index).collect();
        self.original_sinks.retain(|idx, _| live_indices.contains(idx));
        self.checked_non_matching.retain(|idx| live_indices.contains(idx));

        if target_pids.is_empty() {
            return;
        }
        let needs_pw_dump = sink_inputs.iter().any(|si| {
            !si.is_virtual
                && si.sink != app_sink_idx
                && (!self.checked_non_matching.contains(&si.index)
                    || si.process_id.is_some_and(|p| target_pids.contains(&p)))
        });
        if !needs_pw_dump {
            return;
        }

        let pw_nodes = run_cmd("pw-dump", &[])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| parse_pw_dump_audio_nodes(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();

        let matched = match_app_audio_streams(&sink_inputs, &pw_nodes, Some(app_sink_idx), target_pids);
        let matched_indices: HashSet<u32> = matched.iter().map(|(idx, _, _)| *idx).collect();

        for (idx, pid, app_name) in matched {
            if let Some(orig_name) = sink_inputs
                .iter()
                .find(|si| si.index == idx)
                .and_then(|si| sinks.get(&si.sink))
                .filter(|name| name.as_str() != APP_AUDIO_SINK_NAME)
            {
                self.original_sinks
                    .entry(idx)
                    .or_insert_with(|| orig_name.clone());
            }
            if move_sink_input(idx, APP_AUDIO_SINK_NAME) {
                log::info!(
                    "Isolated audio stream '{app_name}' (sink-input {idx}, pid={pid}) -> {APP_AUDIO_SINK_NAME}"
                );
                self.checked_non_matching.remove(&idx);
            }
        }
        for si in &sink_inputs {
            if !si.is_virtual && si.sink != app_sink_idx && !matched_indices.contains(&si.index) {
                self.checked_non_matching.insert(si.index);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for AppAudioRouter {
    fn drop(&mut self) {
        let sinks = list_pactl_sinks();
        let valid_sink_names: HashSet<&str> = sinks
            .values()
            .map(String::as_str)
            .filter(|n| *n != APP_AUDIO_SINK_NAME)
            .collect();
        let app_sink_idx = sinks
            .iter()
            .find(|(_, name)| name.as_str() == APP_AUDIO_SINK_NAME)
            .map(|(&idx, _)| idx);
        let fallback_sink = get_default_sink()
            .filter(|d| d != APP_AUDIO_SINK_NAME && valid_sink_names.contains(d.as_str()))
            .or_else(|| valid_sink_names.iter().next().map(|s| (*s).to_string()));

        if let Some(app_idx) = app_sink_idx {
            for si in list_pactl_sink_inputs() {
                if si.sink != app_idx {
                    continue;
                }
                let restore_target = self
                    .original_sinks
                    .get(&si.index)
                    .map(String::as_str)
                    .filter(|name| valid_sink_names.contains(name))
                    .or(fallback_sink.as_deref());
                if let Some(dest) = restore_target {
                    let _ = move_sink_input(si.index, dest);
                    log::info!(
                        "Restored audio stream '{}' (sink-input {}) -> {dest}",
                        si.app_name,
                        si.index
                    );
                }
            }
        }
        let id_str = self.module_id.to_string();
        let _ = run_cmd("pactl", &["unload-module", &id_str]);
        log::info!(
            "Unloaded isolated app audio sink '{APP_AUDIO_SINK_NAME}' (module_id={})",
            self.module_id
        );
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
fn read_proc_paths_for_windows(windows: &[KwinWindow]) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    for win in windows {
        if win.pid == 0 || out.contains_key(&win.pid) || is_disqualified_window(win) {
            continue;
        }
        let proc_dir = std::path::PathBuf::from("/proc").join(win.pid.to_string());
        let exe = std::fs::read_link(proc_dir.join("exe"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cmd = std::fs::read(proc_dir.join("cmdline"))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
            .unwrap_or_default();
        if !exe.is_empty() || !cmd.is_empty() {
            out.insert(win.pid, format!("{exe} {cmd}"));
        }
    }
    out
}

#[cfg(target_os = "linux")]
type InitialWindow = (u32, String, [i32; 4], Option<[i32; 4]>);

/// Background watcher that keeps a launched game/app's KWin window capture and isolated PipeWire
/// audio sink synchronized without blocking the host's UDP loop.
#[cfg(target_os = "linux")]
pub struct IsolatedAppController {
    isolates_video: bool,
    audio_monitor: Option<String>,
    initial_window: Option<InitialWindow>,
    event_rx: mpsc::Receiver<IsolatedAppEvent>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl IsolatedAppController {
    pub fn start(app: AppLaunchInfo, isolate_video: bool, isolate_audio: bool) -> Self {
        let mut audio_router = if isolate_audio {
            match AppAudioRouter::start() {
                Ok(r) => Some(r),
                Err(e) => {
                    log::warn!("Could not start isolated app audio sink: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        let audio_monitor = audio_router
            .as_ref()
            .map(|_| APP_AUDIO_MONITOR_NAME.to_string());

        let (event_tx, event_rx) = mpsc::channel::<IsolatedAppEvent>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Option<InitialWindow>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let has_bg_work = isolate_video || audio_router.is_some();

        let handle = if has_bg_work {
            let app_bg = app.clone();
            match std::thread::Builder::new()
                .name("ds-app-iso".into())
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok();
                    let mut conn: Option<zbus::Connection> = None;
                    let mut active_capture: Option<(
                        KwinWindow,
                        WindowRank,
                        crate::kwin_capture::KwinCapture,
                    )> = None;
                    let mut sent_initial = false;
                    let poll_every = Duration::from_millis(450);

                    while !stop_bg.load(Ordering::Relaxed) {
                        let cycle_start = Instant::now();
                        let game_pids = crate::steam::collect_app_pids(&app_bg);

                        if isolate_video {
                            // If KWin closed the attached window stream, clear it so we can attach a replacement or show WaitingApp.
                            let closed = active_capture
                                .as_ref()
                                .is_some_and(|(_, _, cap)| cap.is_closed());
                            let closed_uuid = if closed {
                                active_capture.take().map(|(w, _, _)| w.uuid)
                            } else {
                                None
                            };

                            if let Some(ref rt) = rt {
                                if conn.is_none() {
                                    conn = rt
                                        .block_on(async {
                                            tokio::time::timeout(
                                                Duration::from_millis(300),
                                                zbus::Connection::session(),
                                            )
                                            .await
                                        })
                                        .ok()
                                        .and_then(Result::ok);
                                }
                                let windows = match conn.as_ref() {
                                    Some(c) => match rt.block_on(list_kwin_windows_async(c)) {
                                        Ok(w) => Some(w),
                                        Err(e) => {
                                            log::debug!("KWin window query failed: {e:#}");
                                            conn = None;
                                            None
                                        }
                                    },
                                    None => None,
                                };
                                if let Some(windows) = windows {
                                    let proc_paths = if app_bg.install_dir.is_some()
                                        || app_bg.exe_hint.is_some()
                                    {
                                        read_proc_paths_for_windows(&windows)
                                    } else {
                                        HashMap::new()
                                    };
                                    let best = pick_best_window(
                                        &windows,
                                        &app_bg,
                                        &game_pids,
                                        &proc_paths,
                                    );
                                    match (&mut active_capture, best) {
                                        (None, Some((win, rank)))
                                            if closed_uuid.as_deref() != Some(win.uuid.as_str()) =>
                                        {
                                            let title = if win.caption.is_empty() {
                                                app_bg.name.clone()
                                            } else {
                                                win.caption.clone()
                                            };
                                            let target = crate::kwin_capture::CaptureTarget::Window {
                                                uuid: win.uuid.clone(),
                                                title: title.clone(),
                                            };
                                            match crate::kwin_capture::open_kwin_screencast(&target)
                                            {
                                                Ok(cap) => {
                                                    let desktop =
                                                        crate::kwin_capture::desktop_bounds();
                                                    let node_id = cap.node_id;
                                                    let rect = win.rect;
                                                    active_capture =
                                                        Some((win.clone(), rank, cap));
                                                    if !sent_initial {
                                                        sent_initial = true;
                                                        let _ = init_tx.send(Some((
                                                            node_id, title, rect, desktop,
                                                        )));
                                                    } else {
                                                        let _ = event_tx.send(
                                                            IsolatedAppEvent::Attached {
                                                                node_id,
                                                                title,
                                                                rect,
                                                                desktop,
                                                            },
                                                        );
                                                    }
                                                }
                                                Err(e) => {
                                                    log::warn!(
                                                        "Could not open KWin window screencast for '{title}': {e:#}"
                                                    );
                                                }
                                            }
                                        }
                                        (Some((cur_win, cur_rank, cur_cap)), Some((win, rank)))
                                            if win.uuid != cur_win.uuid && rank > *cur_rank =>
                                        {
                                            // Upgrade e.g. a small splash/launcher window to the main fullscreen game window.
                                            let title = if win.caption.is_empty() {
                                                app_bg.name.clone()
                                            } else {
                                                win.caption.clone()
                                            };
                                            let target = crate::kwin_capture::CaptureTarget::Window {
                                                uuid: win.uuid.clone(),
                                                title: title.clone(),
                                            };
                                            if let Ok(new_cap) =
                                                crate::kwin_capture::open_kwin_screencast(&target)
                                            {
                                                let desktop =
                                                    crate::kwin_capture::desktop_bounds();
                                                let node_id = new_cap.node_id;
                                                let rect = win.rect;
                                                *cur_win = win.clone();
                                                *cur_rank = rank;
                                                *cur_cap = new_cap;
                                                let _ = event_tx.send(
                                                    IsolatedAppEvent::Attached {
                                                        node_id,
                                                        title,
                                                        rect,
                                                        desktop,
                                                    },
                                                );
                                            }
                                        }
                                        (Some((cur_win, cur_rank, _)), _) => {
                                            if let Some(updated) =
                                                windows.iter().find(|w| w.uuid == cur_win.uuid)
                                            {
                                                let moved = updated.rect != cur_win.rect;
                                                cur_win.clone_from(updated);
                                                if let Some(r) = window_match_rank(
                                                    updated,
                                                    &app_bg,
                                                    &game_pids,
                                                    &proc_paths,
                                                ) {
                                                    *cur_rank = r;
                                                }
                                                if moved {
                                                    let _ = event_tx.send(
                                                        IsolatedAppEvent::Moved {
                                                            rect: updated.rect,
                                                            desktop: crate::kwin_capture::desktop_bounds(),
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }

                            if closed && active_capture.is_none() {
                                let _ = event_tx.send(IsolatedAppEvent::Closed {
                                    app_name: app_bg.name.clone(),
                                });
                            }
                        }

                        if !sent_initial {
                            sent_initial = true;
                            let _ = init_tx.send(None);
                        }

                        if let Some(ref mut router) = audio_router {
                            let mut audio_pids = game_pids;
                            if let Some((ref win, _, _)) = active_capture
                                && win.pid > 0
                            {
                                let roots: HashSet<u32> = [win.pid].into_iter().collect();
                                audio_pids.extend(crate::steam::collect_pid_tree_for_roots(&roots));
                            }
                            router.sync(&audio_pids);
                        }

                        // Sleep in short slices so Drop can join promptly on disconnect.
                        while !stop_bg.load(Ordering::Relaxed)
                            && cycle_start.elapsed() < poll_every
                        {
                            let left = poll_every.saturating_sub(cycle_start.elapsed());
                            std::thread::sleep(left.min(Duration::from_millis(50)));
                        }
                    }

                    // Drop capture first, then restore streams and unload streamdeck_app_audio.
                    drop(active_capture);
                    drop(audio_router);
                }) {
                Ok(h) => Some(h),
                Err(e) => {
                    log::warn!("Could not spawn isolated app watcher thread: {e}");
                    None
                }
            }
        } else {
            drop(audio_router);
            None
        };

        let initial_window = if isolate_video && handle.is_some() {
            init_rx
                .recv_timeout(Duration::from_millis(350))
                .ok()
                .flatten()
        } else {
            None
        };

        Self {
            isolates_video: isolate_video && handle.is_some(),
            audio_monitor,
            initial_window,
            event_rx,
            stop_flag,
            handle,
        }
    }

    pub fn isolates_video(&self) -> bool {
        self.isolates_video
    }

    pub fn audio_monitor(&self) -> Option<&str> {
        self.audio_monitor.as_deref()
    }

    pub fn take_initial_window(&mut self) -> Option<InitialWindow> {
        self.initial_window.take()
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
            let _ = h.join();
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

    pub fn audio_monitor(&self) -> Option<&str> {
        None
    }

    pub fn take_initial_window(&mut self) -> Option<(u32, String, [i32; 4], Option<[i32; 4]>)> {
        None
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
        let nodes = parse_pw_dump_audio_nodes(pw_dump);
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
        let sis = parse_pactl_sink_inputs(pactl_si);
        let target: HashSet<u32> = [5555].into_iter().collect();
        let matched = match_app_audio_streams(&sis, &nodes, Some(99), &target);
        assert_eq!(matched, vec![(101, 5555, "MyGame".to_string())]);
    }

    #[test]
    fn matches_only_exact_app_audio_sink_module_argument() {
        assert!(argument_matches_app_sink("sink_name=streamdeck_app_audio sink_properties=foo"));
        assert!(!argument_matches_app_sink("sink_name=streamdeck_app_audio_other"));
    }

    #[test]
    fn parses_pactl_sinks_map() {
        let json = r#"[{"index": 52, "name": "hd560s_music"}, {"index": 99, "name": "streamdeck_app_audio"}]"#;
        let sinks = parse_pactl_sinks(json);
        assert_eq!(sinks.get(&52).map(String::as_str), Some("hd560s_music"));
        assert_eq!(sinks.get(&99).map(String::as_str), Some("streamdeck_app_audio"));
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
        let router = AppAudioRouter::start().expect("create isolated null sink");
        let during_default = get_default_sink();
        assert_eq!(
            during_default, before_default,
            "default sink must stay unchanged while isolated sink exists"
        );
        let sinks_during = list_pactl_sinks();
        assert!(
            sinks_during.values().any(|n| n == APP_AUDIO_SINK_NAME),
            "expected streamdeck_app_audio sink to exist"
        );
        let (atx, _arx) = mpsc::sync_channel(4);
        let aenc = crate::audio::AudioEncoder::start_pinned_monitor(APP_AUDIO_MONITOR_NAME, atx)
            .expect("AudioEncoder pinned to streamdeck_app_audio.monitor");
        std::thread::sleep(Duration::from_millis(250));
        assert!(!aenc.needs_restart(), "pinned isolated monitor must stay healthy");
        drop(aenc);
        drop(router);
        let sinks_after = list_pactl_sinks();
        assert!(
            !sinks_after.values().any(|n| n == APP_AUDIO_SINK_NAME),
            "expected streamdeck_app_audio sink to be unloaded on Drop"
        );
        assert_eq!(get_default_sink(), before_default);
        println!("Isolated window capture (HEVC10 1280x800 add-borders) + isolated audio sink verified cleanly.");
    }
}
