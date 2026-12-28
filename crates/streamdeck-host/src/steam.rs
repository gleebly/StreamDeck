use anyhow::{Context, Result};
use streamdeck_proto::packet::{LauncherApp, LauncherAppList};
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const COVER_W: u32 = 200;
const COVER_H: u32 = 300;
const COVER_JPEG_QUALITY: u8 = 80;

/// Steam's own files nest a few levels deep. Each level is a call of the parsers, so a file nested thousands of
/// levels deep would overflow the stack: past this depth the rest of the file is ignored.
const MAX_VDF_DEPTH: usize = 64;
/// Covers kept encoded in memory, at about 14 KB each.
const MAX_CACHED_COVERS: usize = 512;
/// Steam's grid art is a few MB at most; anything far larger is not worth decoding.
const MAX_COVER_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Well-known Steam runtime/redistributable AppIDs that should never clutter the game launcher.
const IGNORED_APP_IDS: &[u32] = &[
    228980,  // Steamworks Common Redistributables
    250820,  // SteamVR
    1070560, // Steam Linux Runtime 1.0 (scout)
    1161040, // Proton BattlEye Runtime
    1391110, // Steam Linux Runtime 2.0 (soldier)
    1493710, // Proton Experimental
    1628350, // Steam Linux Runtime 3.0 (sniper)
    1826330, // Proton EasyAntiCheat Runtime
    1887720, // Proton 7.0
    2180100, // Proton Hotfix
    2348590, // Proton 8.0
    2805730, // Proton 9.0
    3658110, // Proton 10.0
    4183110, // Steam Linux Runtime 4.0
];

fn is_non_game_tool(app_id: u32, name: &str) -> bool {
    if IGNORED_APP_IDS.contains(&app_id) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.starts_with("proton ")
        || lower == "proton"
        || lower.starts_with("steam linux runtime")
        || lower.starts_with("steamworks common")
        || lower.contains("battleye runtime")
        || lower.contains("easyanticheat runtime")
        || lower.contains("dedicated server")
        || lower.ends_with(" soundtrack")
        || lower == "steamvr"
}

/// Minimal, allocation-light recursive Valve KeyValues (VDF/ACF) parser.
#[derive(Debug, Clone)]
enum VdfNode {
    Str(String),
    Map(Vec<(String, VdfNode)>),
}

impl VdfNode {
    fn as_map(&self) -> Option<&[(String, VdfNode)]> {
        match self {
            Self::Map(m) => Some(m),
            Self::Str(_) => None,
        }
    }

    fn get_ci(&self, key: &str) -> Option<&VdfNode> {
        self.as_map()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    fn get_str_ci(&self, key: &str) -> Option<&str> {
        match self.get_ci(key)? {
            Self::Str(s) => Some(s.as_str()),
            Self::Map(_) => None,
        }
    }
}

struct VdfLexer<'a> {
    bytes: &'a [u8],
    pos: usize,
}

enum VdfToken {
    OpenBrace,
    CloseBrace,
    Str(String),
}

impl<'a> VdfLexer<'a> {
    fn new(input: &'a str) -> Self {
        let trimmed = input.strip_prefix('\u{FEFF}').unwrap_or(input);
        Self {
            bytes: trimmed.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else if b == b'/' && self.pos + 1 < self.bytes.len() && self.bytes[self.pos + 1] == b'/' {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn next_token(&mut self) -> Option<VdfToken> {
        self.skip_ws_and_comments();
        if self.pos >= self.bytes.len() {
            return None;
        }
        let b = self.bytes[self.pos];
        if b == b'{' {
            self.pos += 1;
            return Some(VdfToken::OpenBrace);
        }
        if b == b'}' {
            self.pos += 1;
            return Some(VdfToken::CloseBrace);
        }
        if b == b'"' {
            self.pos += 1;
            let mut out = Vec::new();
            while self.pos < self.bytes.len() {
                let c = self.bytes[self.pos];
                if c == b'\\' && self.pos + 1 < self.bytes.len() {
                    let next = self.bytes[self.pos + 1];
                    match next {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        other => out.push(other),
                    }
                    self.pos += 2;
                } else if c == b'"' {
                    self.pos += 1;
                    break;
                } else {
                    out.push(c);
                    self.pos += 1;
                }
            }
            return Some(VdfToken::Str(String::from_utf8_lossy(&out).into_owned()));
        }
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let c = self.bytes[self.pos];
            if c.is_ascii_whitespace()
                || c == b'{'
                || c == b'}'
                || c == b'"'
                || (c == b'/'
                    && self.pos + 1 < self.bytes.len()
                    && self.bytes[self.pos + 1] == b'/')
            {
                break;
            }
            self.pos += 1;
        }
        Some(VdfToken::Str(
            String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned(),
        ))
    }

    fn parse_map(&mut self, inside_braces: bool, depth: usize) -> Vec<(String, VdfNode)> {
        let mut entries = Vec::new();
        if depth > MAX_VDF_DEPTH {
            log::warn!("VDF file nested deeper than {MAX_VDF_DEPTH} levels; ignoring the rest of it");
            self.pos = self.bytes.len();
            return entries;
        }
        while let Some(tok) = self.next_token() {
            let key = match tok {
                VdfToken::CloseBrace => {
                    if inside_braces {
                        break;
                    }
                    continue;
                }
                VdfToken::OpenBrace => {
                    let _ = self.parse_map(true, depth + 1);
                    continue;
                }
                VdfToken::Str(s) => s,
            };
            let Some(val_tok) = self.next_token() else {
                break;
            };
            match val_tok {
                VdfToken::OpenBrace => {
                    let child = self.parse_map(true, depth + 1);
                    entries.push((key, VdfNode::Map(child)));
                }
                VdfToken::CloseBrace => {
                    if inside_braces {
                        break;
                    }
                }
                VdfToken::Str(s) => {
                    entries.push((key, VdfNode::Str(s)));
                }
            }
        }
        entries
    }
}

fn parse_vdf(input: &str) -> VdfNode {
    let mut lex = VdfLexer::new(input);
    VdfNode::Map(lex.parse_map(false, 0))
}

fn find_steam_roots() -> Vec<PathBuf> {
    #[cfg(target_os = "windows")]
    let candidates: Vec<PathBuf> = {
        let mut v = Vec::new();
        // Query HKCU\Software\Valve\Steam SteamPath if available
        if let Ok(out) = Command::new("reg")
            .args(["query", r"HKCU\Software\Valve\Steam", "/v", "SteamPath"])
            .output()
            && out.status.success()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            for line in txt.lines() {
                if let Some(pos) = line.find("REG_SZ") {
                    let p = line[pos + 6..].trim();
                    if !p.is_empty() {
                        v.push(PathBuf::from(p));
                    }
                }
            }
        }
        if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
            v.push(PathBuf::from(pf86).join("Steam"));
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            v.push(PathBuf::from(pf).join("Steam"));
        }
        v.push(PathBuf::from(r"C:\Program Files (x86)\Steam"));
        v.push(PathBuf::from(r"D:\Steam"));
        v.push(PathBuf::from(r"E:\Steam"));
        v
    };

    #[cfg(not(target_os = "windows"))]
    let candidates: Vec<PathBuf> = {
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()));
        vec![
            home.join(".local/share/Steam"),
            home.join(".steam/steam"),
            home.join(".steam/root"),
            home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        ]
    };

    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut roots = Vec::new();
    for c in candidates {
        if c.join("steamapps").is_dir() {
            let canon = std::fs::canonicalize(&c).unwrap_or_else(|_| c.clone());
            if seen_canon.insert(canon) {
                roots.push(c);
            }
        }
    }
    roots
}

fn parse_library_folders(steam_root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    let mut push_lib = |p: PathBuf| {
        let sa = p.join("steamapps");
        if sa.is_dir() {
            let canon = std::fs::canonicalize(&sa).unwrap_or_else(|_| sa.clone());
            if seen.insert(canon) {
                out.push(p);
            }
        }
    };

    push_lib(steam_root.to_path_buf());

    let vdf_path = steam_root.join("steamapps/libraryfolders.vdf");
    if let Ok(text) = std::fs::read_to_string(&vdf_path) {
        let root = parse_vdf(&text);
        if let Some(lf) = root.get_ci("libraryfolders").and_then(|n| n.as_map()) {
            for (_k, v) in lf {
                if let Some(p) = v.get_str_ci("path") {
                    push_lib(PathBuf::from(p));
                } else if let VdfNode::Str(p) = v {
                    push_lib(PathBuf::from(p));
                }
            }
        }
    }
    out
}

/// Scans `userdata/*/config/localconfig.vdf` across all local Steam accounts and collects
/// the maximum `LastPlayed` Unix timestamp per AppID (catches games whose `.acf` has `LastPlayed=0`!).
fn collect_localconfig_last_played(steam_root: &Path) -> HashMap<u32, u64> {
    let mut map: HashMap<u32, u64> = HashMap::new();
    let userdata = steam_root.join("userdata");
    let Ok(rd) = std::fs::read_dir(&userdata) else {
        return map;
    };
    for entry in rd.flatten() {
        let cfg = entry.path().join("config/localconfig.vdf");
        let Ok(text) = std::fs::read_to_string(&cfg) else {
            continue;
        };
        let root = parse_vdf(&text);
        let apps_node = root
            .get_ci("UserLocalConfigStore")
            .and_then(|n| n.get_ci("Software"))
            .and_then(|n| n.get_ci("Valve"))
            .and_then(|n| n.get_ci("Steam"))
            .and_then(|n| n.get_ci("apps"));
        if let Some(apps) = apps_node.and_then(|n| n.as_map()) {
            for (aid_str, app_node) in apps {
                if let Ok(app_id) = aid_str.parse::<u32>()
                    && let Some(lp_str) = app_node.get_str_ci("LastPlayed")
                    && let Ok(lp) = lp_str.parse::<u64>()
                    && lp > 0
                {
                    map.entry(app_id)
                        .and_modify(|cur| *cur = (*cur).max(lp))
                        .or_insert(lp);
                }
            }
        }
    }
    map
}

/// Metadata for isolating a launched game/app's window and audio stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppLaunchInfo {
    pub app_id: u32,
    pub name: String,
    pub is_non_steam: bool,
    pub install_dir: Option<PathBuf>,
    pub exe_hint: Option<PathBuf>,
}

/// Extracts a Steam AppID (32-bit standard or 64-bit non-Steam shortcut GameID) from raw
/// NUL-delimited `/proc/<pid>/environ` bytes.
pub(crate) fn parse_steam_env_appid(environ: &[u8]) -> Option<u32> {
    for item in environ.split(|&b| b == 0) {
        if let Some(val) = item
            .strip_prefix(b"SteamGameId=")
            .or_else(|| item.strip_prefix(b"SteamAppId="))
            && let Ok(val_str) = std::str::from_utf8(val)
            && let Ok(raw_id) = val_str.parse::<u64>()
            && raw_id > 0
        {
            let aid = if raw_id <= u32::MAX as u64 {
                raw_id as u32
            } else if (raw_id & 0xFFFF_FFFF) == 0x0200_0000 {
                // 64-bit Steam non-Steam shortcut GameID: `(appid << 32) | 0x02000000`
                (raw_id >> 32) as u32
            } else {
                0
            };
            if aid > 0 {
                return Some(aid);
            }
        }
    }
    None
}

/// Parses `(state_char, ppid)` from a `/proc/<pid>/stat` line (handling spaces and parentheses in comm).
pub(crate) fn parse_proc_stat_ppid(stat: &str) -> Option<(char, u32)> {
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 1..)?.trim_start();
    let mut parts = rest.split_whitespace();
    let state = parts.next()?.chars().next()?;
    let ppid = parts.next()?.parse::<u32>().ok()?;
    Some((state, ppid))
}

/// Returns `roots` plus every descendant reachable through `children_by_ppid`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn collect_descendants(
    roots: &HashSet<u32>,
    children_by_ppid: &HashMap<u32, Vec<u32>>,
) -> HashSet<u32> {
    let mut out = roots.clone();
    let mut queue: std::collections::VecDeque<u32> = roots.iter().copied().collect();
    while let Some(pid) = queue.pop_front() {
        if let Some(children) = children_by_ppid.get(&pid) {
            for &child in children {
                if out.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    }
    out
}

/// Processes belonging to the Steam launcher itself rather than a launched game.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn is_steam_launcher_comm(comm: &str) -> bool {
    matches!(
        comm.trim().to_ascii_lowercase().as_str(),
        "steam" | "steamwebhelper" | "steam-runtime-l" | "gldriverquery" | "fossilize_repla"
    )
}

/// Executable names that are generic interpreters/wrappers and must never be used alone to match a game.
pub(crate) fn is_generic_launcher_exe(exe_name: &str) -> bool {
    let lower = exe_name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    matches!(
        stem,
        "sh" | "bash"
            | "dash"
            | "fish"
            | "gamescope"
            | "gamemoderun"
            | "mangohud"
            | "bwrap"
            | "snap"
            | "lutris"
            | "heroic"
            | "zsh"
            | "env"
            | "flatpak"
            | "flatpak-spawn"
            | "steam"
            | "steamwebhelper"
            | "proton"
            | "wine"
            | "wine64"
            | "wine-preloader"
            | "wine64-preloader"
            | "wineserver"
            | "python"
            | "python3"
            | "java"
            | "javaw"
            | "explorer"
            | "cmd"
            | "powershell"
            | "rundll32"
    ) || stem.starts_with("python")
        || stem.starts_with("wine")
}

fn normalized_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

/// A launcher working directory can be shared by every program on the desktop.
fn usable_install_dir(dir: &Path, exe: Option<&Path>) -> bool {
    let dir = normalized_path(dir);
    let path = match dir.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &dir[2..],
        _ => dir.as_str(),
    };
    if !path.starts_with('/')
        || path.contains("//")
        || path.split('/').any(|c| matches!(c, "." | ".."))
        || matches!(
            path,
            "/usr"
                | "/usr/local"
                | "/usr/share"
                | "/usr/local/share"
                | "/usr/lib"
                | "/usr/lib64"
                | "/lib"
                | "/lib64"
                | "/opt"
                | "/home"
                | "/root"
                | "/var"
                | "/var/tmp"
                | "/etc"
                | "/tmp"
                | "/run"
                | "/proc"
                | "/dev"
                | "/sys"
                | "/srv"
                | "/mnt"
                | "/media"
                | "/games"
                | "/users"
                | "/windows"
                | "/windows/system32"
                | "/windows/syswow64"
                | "/program files"
                | "/program files (x86)"
                | "/programdata"
        )
        || ["/bin", "/sbin", "/.local/share", "/steamapps/common"].iter().any(|suffix| path.ends_with(suffix))
        || ["/home/", "/users/"].iter().any(|prefix| path.strip_prefix(prefix).is_some_and(|p| !p.contains('/')))
        || ["HOME", "USERPROFILE"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|home| normalized_path(Path::new(&home)) == dir))
    {
        return false;
    }
    !exe.is_some_and(|exe| {
        normalized_path(exe)
            .rsplit_once('/')
            .is_some_and(|(parent, name)| dir == parent && is_generic_launcher_exe(name))
    })
}

fn shortcut_install_dir(start: Option<&Path>, exe: Option<&Path>) -> Option<PathBuf> {
    start.into_iter().chain(exe.and_then(Path::parent)).find(|dir| usable_install_dir(dir, exe)).map(Path::to_owned)
}

#[cfg(any(target_os = "linux", test))]
struct AppPathHints {
    dir: Option<String>,
    exe: Option<String>,
}

#[cfg(any(target_os = "linux", test))]
impl AppPathHints {
    fn new(app: &AppLaunchInfo) -> Self {
        let dir = app
            .install_dir
            .as_deref()
            .filter(|dir| usable_install_dir(dir, app.exe_hint.as_deref()))
            .map(normalized_path);
        let exe = app.exe_hint.as_deref().map(normalized_path).filter(|exe| {
            let name = exe.rsplit('/').next().unwrap_or_default();
            name.len() >= 4 && !is_generic_launcher_exe(name)
        });
        Self { dir, exe }
    }

    fn matches(&self, proc_text: &str) -> bool {
        let hay = proc_text.replace('\\', "/").to_ascii_lowercase();
        // Real /proc arguments are NUL-separated. Spaces inside those paths are literal.
        let nul_separated = hay.contains('\0');
        let delimiter = |c: char| (!nul_separated && c.is_whitespace()) || matches!(c, '\0' | '"' | '\'');
        let matches = |needle: &str, directory: bool| {
            let bare = !needle.contains('/');
            hay.match_indices(needle).any(|(idx, _)| {
                let before = hay[..idx].chars().next_back();
                let after = hay[idx + needle.len()..].chars().next();
                before.is_none_or(|c| delimiter(c) || c == '=' || c == ':' || (bare && c == '/'))
                    && after.is_none_or(|c| delimiter(c) || (directory && c == '/'))
            })
        };
        self.dir.as_deref().is_some_and(|dir| matches(dir, true))
            || self.exe.as_deref().is_some_and(|exe| matches(exe, false))
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn path_matches_app(proc_text: &str, app: &AppLaunchInfo) -> bool {
    AppPathHints::new(app).matches(proc_text)
}

/// A single poll's live process tree, reused when a KWin PID supplies another audio root.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct AppProcesses {
    pub pids: HashSet<u32>,
    pub paths: HashMap<u32, String>,
    children: HashMap<u32, Vec<u32>>,
    launchers: HashSet<u32>,
}

#[cfg(target_os = "linux")]
impl AppProcesses {
    pub fn include_window(&mut self, pid: u32) {
        if pid > 0 && !self.launchers.contains(&pid) && !self.pids.contains(&pid) {
            self.pids.extend(collect_descendants(&HashSet::from([pid]), &self.children));
            self.pids.retain(|pid| !self.launchers.contains(pid));
        }
    }
}

#[cfg(target_os = "linux")]
pub fn collect_app_pids(info: &AppLaunchInfo) -> AppProcesses {
    let mut snapshot = AppProcesses::default();
    let hints = AppPathHints::new(info);
    let Ok(proc_dir) = std::fs::read_dir("/proc") else {
        return snapshot;
    };
    for entry in proc_dir.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        let proc_path = entry.path();
        let Ok(stat) = std::fs::read_to_string(proc_path.join("stat")) else { continue };
        let Some((state, ppid)) = parse_proc_stat_ppid(&stat) else { continue };
        if state == 'Z' {
            continue;
        }
        snapshot.children.entry(ppid).or_default().push(pid);
        if std::fs::read_to_string(proc_path.join("comm")).is_ok_and(|comm| is_steam_launcher_comm(&comm)) {
            snapshot.launchers.insert(pid);
            continue;
        }
        if std::fs::read(proc_path.join("environ")).is_ok_and(|env| parse_steam_env_appid(&env) == Some(info.app_id)) {
            snapshot.pids.insert(pid);
            continue;
        }
        if hints.dir.is_some() || hints.exe.is_some() {
            let exe = std::fs::read_link(proc_path.join("exe")).unwrap_or_default();
            let cmd = std::fs::read(proc_path.join("cmdline")).unwrap_or_default();
            let paths = format!("{}\0{}", exe.display(), String::from_utf8_lossy(&cmd));
            if hints.matches(&paths) {
                snapshot.pids.insert(pid);
                snapshot.paths.insert(pid, paths);
            }
        }
    }
    snapshot.pids = collect_descendants(&snapshot.pids, &snapshot.children);
    snapshot.pids.retain(|pid| !snapshot.launchers.contains(pid));
    snapshot
}

/// Detects the currently running Steam game (or non-Steam Steam shortcut) AppID by inspecting
/// `/proc/<pid>/environ` for `SteamAppId=` / `SteamGameId=` among our own user processes.
fn detect_running_steam_app(installed_ids: &HashSet<u32>) -> u32 {
    let Ok(proc_dir) = std::fs::read_dir("/proc") else {
        return 0;
    };
    for entry in proc_dir.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let stat_path = entry.path().join("stat");
        if let Ok(stat) = std::fs::read_to_string(&stat_path)
            && let Some((state, _)) = parse_proc_stat_ppid(&stat)
            && state == 'Z'
        {
            continue;
        }
        let env_path = entry.path().join("environ");
        let Ok(bytes) = std::fs::read(&env_path) else {
            continue;
        };
        if let Some(aid) = parse_steam_env_appid(&bytes)
            && installed_ids.contains(&aid)
        {
            return aid;
        }
    }
    0
}

#[derive(Debug, Clone)]
struct NonSteamShortcut {
    app_id: u32,
    name: String,
    last_played: u64,
    icon: Option<PathBuf>,
    exe: Option<PathBuf>,
    start_dir: Option<PathBuf>,
    source_mtime: std::time::SystemTime,
}

/// Computes the classic Steam shortcut CRC32 AppID if an older `shortcuts.vdf` omits the `appid` field.
fn compute_shortcut_appid(exe: &str, app_name: &str) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in exe.as_bytes().iter().chain(app_name.as_bytes().iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    (!crc) | 0x8000_0000
}

fn read_cstr(data: &[u8], pos: &mut usize) -> Option<String> {
    let start = *pos;
    let rel_end = data.get(start..)?.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&data[start..start + rel_end]).into_owned();
    *pos = start + rel_end + 1;
    Some(s)
}

#[derive(Debug, Clone)]
enum BinVdfVal {
    Str(String),
    U32(u32),
    Map(Vec<(String, BinVdfVal)>),
}

impl BinVdfVal {
    fn as_map(&self) -> Option<&[(String, BinVdfVal)]> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }

    fn get_ci(&self, key: &str) -> Option<&BinVdfVal> {
        self.as_map()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    fn get_str_ci(&self, key: &str) -> Option<&str> {
        match self.get_ci(key)? {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn get_u32_ci(&self, key: &str) -> Option<u32> {
        match self.get_ci(key)? {
            Self::U32(v) => Some(*v),
            Self::Str(s) => s.parse::<u32>().ok(),
            _ => None,
        }
    }
}

fn parse_binary_vdf_map(data: &[u8], pos: &mut usize, depth: usize) -> Vec<(String, BinVdfVal)> {
    let mut out = Vec::new();
    if depth > MAX_VDF_DEPTH {
        log::warn!("Binary VDF file nested deeper than {MAX_VDF_DEPTH} levels; ignoring the rest of it");
        *pos = data.len();
        return out;
    }
    while *pos < data.len() {
        let tag = data[*pos];
        *pos += 1;
        if tag == 0x08 {
            break;
        }
        let Some(key) = read_cstr(data, pos) else {
            break;
        };
        match tag {
            0x00 => {
                let child = parse_binary_vdf_map(data, pos, depth + 1);
                out.push((key, BinVdfVal::Map(child)));
            }
            0x01 => {
                let Some(val) = read_cstr(data, pos) else {
                    break;
                };
                out.push((key, BinVdfVal::Str(val)));
            }
            0x02 => {
                if *pos + 4 > data.len() {
                    break;
                }
                let val = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap());
                *pos += 4;
                out.push((key, BinVdfVal::U32(val)));
            }
            0x03 | 0x04 | 0x06 => {
                // Float32, Ptr, Color (4 bytes each)
                if *pos + 4 > data.len() {
                    break;
                }
                *pos += 4;
            }
            0x05 => {
                // WString (UTF-16LE NUL-terminated)
                while *pos + 2 <= data.len() {
                    let unit = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
                    *pos += 2;
                    if unit == 0 {
                        break;
                    }
                }
            }
            0x07 | 0x0A => {
                // 64-bit uint / int64 (8 bytes)
                if *pos + 8 > data.len() {
                    break;
                }
                *pos += 8;
            }
            _ => break,
        }
    }
    out
}

fn parse_shortcuts_vdf(data: &[u8], source_mtime: std::time::SystemTime) -> Vec<NonSteamShortcut> {
    let mut pos = 0usize;
    let root = BinVdfVal::Map(parse_binary_vdf_map(data, &mut pos, 0));
    let Some(shortcuts) = root.get_ci("shortcuts").and_then(|v| v.as_map()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (_idx, entry) in shortcuts {
        if entry.get_u32_ci("IsHidden").unwrap_or(0) != 0 {
            continue;
        }
        let name = entry
            .get_str_ci("AppName")
            .or_else(|| entry.get_str_ci("appname"))
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let exe_raw = entry.get_str_ci("Exe").unwrap_or("");
        let exe_clean = exe_raw.trim().trim_matches('"');
        let exe = (!exe_clean.is_empty()).then(|| PathBuf::from(exe_clean));
        let start_dir_raw = entry.get_str_ci("StartDir").unwrap_or("");
        let start_dir_clean = start_dir_raw.trim().trim_matches('"');
        let start_dir = (!start_dir_clean.is_empty()).then(|| PathBuf::from(start_dir_clean));
        let app_id = entry
            .get_u32_ci("appid")
            .filter(|&id| id != 0)
            .unwrap_or_else(|| compute_shortcut_appid(exe_raw, &name));
        let last_played = entry.get_u32_ci("LastPlayTime").unwrap_or(0) as u64;
        let icon = entry
            .get_str_ci("icon")
            .map(|s| s.trim().trim_matches('"'))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                        matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg")
                    })
            });
        out.push(NonSteamShortcut {
            app_id,
            name,
            last_played,
            icon,
            exe,
            start_dir,
            source_mtime,
        });
    }
    out
}

/// Scans `userdata/*/config/shortcuts.vdf` across all local Steam accounts and deduplicates by `app_id`.
fn collect_non_steam_shortcuts(steam_roots: &[PathBuf]) -> HashMap<u32, NonSteamShortcut> {
    let mut map: HashMap<u32, NonSteamShortcut> = HashMap::new();
    for root in steam_roots {
        let userdata = root.join("userdata");
        let Ok(rd) = std::fs::read_dir(&userdata) else {
            continue;
        };
        for entry in rd.flatten() {
            let vdf_path = entry.path().join("config/shortcuts.vdf");
            let Ok(bytes) = std::fs::read(&vdf_path) else {
                continue;
            };
            let mtime = std::fs::metadata(&vdf_path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            for sc in parse_shortcuts_vdf(&bytes, mtime) {
                map.entry(sc.app_id)
                    .and_modify(|cur| {
                        let better_lp = sc.last_played > cur.last_played;
                        let same_lp_newer =
                            sc.last_played == cur.last_played && sc.source_mtime > cur.source_mtime;
                        if better_lp || same_lp_newer {
                            *cur = sc.clone();
                        } else if cur.icon.is_none() && sc.icon.is_some() {
                            cur.icon = sc.icon.clone();
                        }
                    })
                    .or_insert(sc);
            }
        }
    }
    map
}

/// Index every account once, preferring posters over landscape and hero images.
fn index_custom_grid_art(steam_roots: &[PathBuf]) -> HashMap<u32, PathBuf> {
    let mut art = HashMap::new();
    let suffixes = ["p.png", "p.jpg", ".png", ".jpg", "_hero.png", "_hero.jpg"];
    for root in steam_roots {
        let Ok(users) = std::fs::read_dir(root.join("userdata")) else { continue };
        for user in users.flatten() {
            let Ok(files) = std::fs::read_dir(user.path().join("config/grid")) else { continue };
            for file in files.flatten() {
                let name = file.file_name().to_string_lossy().to_ascii_lowercase();
                let suffix = name.trim_start_matches(|c: char| c.is_ascii_digit());
                let Some(rank) = suffixes.iter().position(|s| *s == suffix) else { continue };
                let Ok(id) = name[..name.len() - suffix.len()].parse::<u32>() else { continue };
                if art.get(&id).is_none_or(|(old, _)| rank < *old) && file.path().is_file() {
                    art.insert(id, (rank, file.path()));
                }
            }
        }
    }
    art.into_iter().map(|(id, (_, path))| (id, path)).collect()
}

fn find_cover_art_file(
    steam_roots: &[PathBuf],
    grid: &HashMap<u32, PathBuf>,
    app_id: u32,
    icon_fallback: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = grid.get(&app_id) {
        return Some(path.clone());
    }

    // 2. Standard Steam librarycache vertical capsule / cover art
    let preferred_names = [
        "library_600x900.jpg",
        "library_capsule.jpg",
        "library_600x900_2x.jpg",
        "library_header.jpg",
        "header.jpg",
    ];
    for root in steam_roots {
        let app_dir = root.join("appcache/librarycache").join(app_id.to_string());
        if !app_dir.is_dir() {
            continue;
        }
        // Collect all files up to depth 2 inside `<librarycache>/<app_id>`
        let mut files = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&app_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_file() {
                    files.push(p);
                } else if p.is_dir()
                    && let Ok(sub) = std::fs::read_dir(&p)
                {
                    for sub_ent in sub.flatten() {
                        let sp = sub_ent.path();
                        if sp.is_file() {
                            files.push(sp);
                        }
                    }
                }
            }
        }
        for want in preferred_names {
            if let Some(found) = files.iter().find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(want))
            }) {
                return Some(found.clone());
            }
        }
    }

    // 3. Shortcut icon image fallback if present
    icon_fallback.filter(|p| p.is_file()).map(Path::to_path_buf)
}

/// Decodes a cover image file, refusing ones too large to be real cover art before reading or allocating much.
fn decode_cover_file(path: &Path) -> Option<image::DynamicImage> {
    let len = std::fs::metadata(path).ok()?.len();
    if len > MAX_COVER_FILE_BYTES {
        log::warn!("Skipping cover {}: {len} bytes is too large", path.display());
        return None;
    }
    let mut reader = image::ImageReader::open(path).ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    match reader.decode() {
        Ok(img) => Some(img),
        Err(e) => {
            log::warn!("Skipping cover {}: {e}", path.display());
            None
        }
    }
}

/// The system's host name (Windows: `COMPUTERNAME`), else `PC`.
pub(crate) fn read_hostname() -> String {
    #[cfg(target_os = "windows")]
    if let Ok(name) = std::env::var("COMPUTERNAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    if let Ok(s) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "PC".to_string())
}

#[derive(Clone, PartialEq)]
struct CoverSource {
    path: PathBuf,
    modified: std::time::SystemTime,
    size: u64,
}

/// Manages Steam library discovery, LastPlayed sorting, cover art thumbnail caching,
/// and detached game launching on the host PC.
pub struct SteamLibrary {
    steam_roots: Vec<PathBuf>,
    cover_paths: HashMap<u32, PathBuf>,
    cover_jpeg_cache: HashMap<u32, (CoverSource, Option<Vec<u8>>)>,
    app_names: HashMap<u32, String>,
    install_dirs: HashMap<u32, PathBuf>,
    exe_hints: HashMap<u32, PathBuf>,
    non_steam_ids: HashSet<u32>,
    recent_launch_nonces: Vec<[u8; 16]>,
}

impl SteamLibrary {
    pub fn new() -> Self {
        let steam_roots = find_steam_roots();
        log::info!("Steam library roots detected: {:?}", steam_roots);
        Self {
            steam_roots,
            cover_paths: HashMap::new(),
            cover_jpeg_cache: HashMap::new(),
            app_names: HashMap::new(),
            install_dirs: HashMap::new(),
            exe_hints: HashMap::new(),
            non_steam_ids: HashSet::new(),
            recent_launch_nonces: Vec::new(),
        }
    }

    /// Launch metadata for isolating the launched game's window and audio (`None` for Desktop `app_id == 0`).
    pub fn app_launch_info(&self, app_id: u32) -> Option<AppLaunchInfo> {
        if app_id == 0 {
            return None;
        }
        Some(AppLaunchInfo {
            app_id,
            name: self
                .app_names
                .get(&app_id)
                .cloned()
                .unwrap_or_else(|| format!("Steam App {app_id}")),
            is_non_steam: self.non_steam_ids.contains(&app_id),
            install_dir: self.install_dirs.get(&app_id).cloned(),
            exe_hint: self.exe_hints.get(&app_id).cloned(),
        })
    }

    /// Scans all Steam libraries and returns `[Desktop, ...installed games sorted by LastPlayed DESC]`.
    pub fn build_app_list(&mut self) -> LauncherAppList {
        if self.steam_roots.is_empty() {
            self.steam_roots = find_steam_roots();
        }

        let mut local_lp: HashMap<u32, u64> = HashMap::new();
        let mut lib_paths: Vec<PathBuf> = Vec::new();
        let mut seen_libs: HashSet<PathBuf> = HashSet::new();

        for root in &self.steam_roots {
            for (aid, ts) in collect_localconfig_last_played(root) {
                local_lp
                    .entry(aid)
                    .and_modify(|cur| *cur = (*cur).max(ts))
                    .or_insert(ts);
            }
            for lp in parse_library_folders(root) {
                let canon = std::fs::canonicalize(&lp).unwrap_or_else(|_| lp.clone());
                if seen_libs.insert(canon) {
                    lib_paths.push(lp);
                }
            }
        }

        let grid = index_custom_grid_art(&self.steam_roots);
        self.cover_paths.clear();
        self.app_names.clear();
        self.install_dirs.clear();
        self.exe_hints.clear();
        let mut games_map: HashMap<u32, LauncherApp> = HashMap::new();
        for lib in &lib_paths {
            let steamapps = lib.join("steamapps");
            let Ok(rd) = std::fs::read_dir(&steamapps) else {
                continue;
            };
            for ent in rd.flatten() {
                let path = ent.path();
                let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !fname.starts_with("appmanifest_") || !fname.ends_with(".acf") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let vdf = parse_vdf(&text);
                let Some(state) = vdf.get_ci("AppState") else {
                    continue;
                };
                let Some(app_id) = state.get_str_ci("appid").and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                let Some(name) = state.get_str_ci("name").map(|s| s.trim().to_string()) else {
                    continue;
                };
                if name.is_empty() || is_non_game_tool(app_id, &name) {
                    continue;
                }
                // StateFlags bit 4 = Fully Installed (ignore half-uninstalled manifests)
                let state_flags = state
                    .get_str_ci("StateFlags")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(4);
                if (state_flags & 4) == 0 {
                    continue;
                }

                let acf_lp = state
                    .get_str_ci("LastPlayed")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let last_played = acf_lp.max(local_lp.get(&app_id).copied().unwrap_or(0));

                let cover_path = find_cover_art_file(&self.steam_roots, &grid, app_id, None);
                let has_cover = cover_path.is_some();
                if let Some(cp) = cover_path {
                    self.cover_paths.insert(app_id, cp);
                }
                if let Some(dir) = state.get_str_ci("installdir").map(str::trim).filter(|d| !d.is_empty()) {
                    let path = lib.join("steamapps/common").join(dir);
                    if usable_install_dir(&path, None) {
                        self.install_dirs.insert(app_id, path);
                    }
                }
                self.app_names.insert(app_id, name.clone());

                games_map.insert(
                    app_id,
                    LauncherApp {
                        app_id,
                        name,
                        last_played,
                        has_cover,
                        is_running: false,
                    },
                );
            }
        }

        // Also include ALL Non-Steam Games added to Steam (`userdata/*/config/shortcuts.vdf`)!
        self.non_steam_ids.clear();
        for (app_id, sc) in collect_non_steam_shortcuts(&self.steam_roots) {
            if games_map.contains_key(&app_id) || is_non_game_tool(app_id, &sc.name) {
                continue;
            }
            let last_played = sc.last_played.max(local_lp.get(&app_id).copied().unwrap_or(0));
            let cover_path = find_cover_art_file(&self.steam_roots, &grid, app_id, sc.icon.as_deref());
            let has_cover = cover_path.is_some();
            if let Some(cp) = cover_path {
                self.cover_paths.insert(app_id, cp);
            }
            self.non_steam_ids.insert(app_id);
            if let Some(dir) = shortcut_install_dir(sc.start_dir.as_deref(), sc.exe.as_deref()) {
                self.install_dirs.insert(app_id, dir);
            }
            if let Some(exe) = sc.exe.clone() {
                self.exe_hints.insert(app_id, exe);
            }
            self.app_names.insert(app_id, sc.name.clone());

            games_map.insert(
                app_id,
                LauncherApp {
                    app_id,
                    name: sc.name,
                    last_played,
                    has_cover,
                    is_running: false,
                },
            );
        }

        let installed_ids: HashSet<u32> = games_map.keys().copied().collect();
        self.cover_jpeg_cache.retain(|aid, (cached_path, _)| {
            installed_ids.contains(aid) && self.cover_paths.get(aid) == Some(&cached_path.path)
        });
        let running_app_id = detect_running_steam_app(&installed_ids);

        let mut games: Vec<LauncherApp> = games_map
            .into_values()
            .map(|mut g| {
                g.is_running = running_app_id != 0 && g.app_id == running_app_id;
                g
            })
            .collect();

        // Sort strictly by Last Played DESC, then alphabetically by title
        games.sort_by(|a, b| {
            b.last_played
                .cmp(&a.last_played)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });

        // Always put Desktop first!
        let mut apps = Vec::with_capacity(games.len() + 1);
        apps.push(LauncherApp {
            app_id: 0,
            name: "Desktop".to_string(),
            last_played: 0,
            has_cover: false,
            is_running: false,
        });
        apps.extend(games);

        LauncherAppList {
            host_name: read_hostname(),
            running_app_id,
            apps,
        }
    }

    /// Returns a resized 200x300 JPEG thumbnail for `app_id` (cached in memory after first encode).
    ///
    /// Only for apps of the last scan: the id comes from the network, and an unknown one would cost a search of
    /// the disk and a place in the cache each time.
    pub fn get_cover_jpeg(&mut self, app_id: u32) -> Option<&[u8]> {
        let path = self.cover_paths.get(&app_id)?;
        let meta = path.metadata().ok()?;
        let source = CoverSource { path: path.clone(), modified: meta.modified().ok()?, size: meta.len() };
        if self.cover_jpeg_cache.get(&app_id).is_some_and(|(cached, _)| cached == &source) {
            return self.cover_jpeg_cache.get(&app_id)?.1.as_deref();
        }
        let encoded = (|| {
            let img = decode_cover_file(path)?;
            let resized =
                img.resize_to_fill(COVER_W, COVER_H, image::imageops::FilterType::Triangle);
            let rgb = resized.to_rgb8();
            let mut jpeg_bytes = Vec::with_capacity(14 * 1024);
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
                Cursor::new(&mut jpeg_bytes),
                COVER_JPEG_QUALITY,
            );
            encoder.encode_image(&rgb).ok()?;
            log::debug!(
                "Encoded cover thumbnail for app_id={} ({} bytes from {:?})",
                app_id,
                jpeg_bytes.len(),
                path.file_name().unwrap_or_default()
            );
            Some(jpeg_bytes)
        })();
        self.cover_jpeg_cache.remove(&app_id);
        if self.cover_jpeg_cache.len() >= MAX_CACHED_COVERS
            && let Some(&evict) = self.cover_jpeg_cache.keys().next()
        {
            self.cover_jpeg_cache.remove(&evict);
        }
        self.cover_jpeg_cache.insert(app_id, (source, encoded));
        self.cover_jpeg_cache
            .get(&app_id)
            .and_then(|(_, v)| v.as_deref())
    }

    /// Launches a Steam game (or acknowledges Desktop for `app_id == 0`) with UDP retry deduplication.
    pub fn launch_app(&mut self, app_id: u32, nonce: [u8; 16]) -> Result<String> {
        if app_id == 0 {
            return Ok("Desktop".to_string());
        }
        let name = self
            .app_names
            .get(&app_id)
            .cloned()
            .unwrap_or_else(|| format!("Steam App {app_id}"));

        // Deduplicate UDP retries with the same nonce so a game is never double-launched!
        if self.recent_launch_nonces.contains(&nonce) {
            return Ok(format!("Launching {name}"));
        }

        // If already running, just resume without re-invoking Steam!
        let mut check_set = HashSet::new();
        check_set.insert(app_id);
        if detect_running_steam_app(&check_set) == app_id {
            self.record_launch_nonce(nonce);
            log::info!(
                "Steam game {} ({}) is already running — resuming stream!",
                name,
                app_id
            );
            return Ok(format!("Resuming {name}"));
        }

        // Non-Steam shortcuts use Steam's 64-bit GameID `(appid << 32) | 0x02000000`
        let uri = if self.non_steam_ids.contains(&app_id) {
            let game_id64 = ((app_id as u64) << 32) | 0x0200_0000;
            format!("steam://rungameid/{game_id64}")
        } else {
            format!("steam://rungameid/{app_id}")
        };
        log::info!("Launching Steam game '{}' via {}", name, uri);

        #[cfg(target_os = "windows")]
        let spawned = Command::new("cmd")
            .args(["/C", "start", "", &uri])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to launch {uri} on Windows"))?;

        // The host's own setting for its encoder is not for games; one the user made is.
        #[cfg(not(target_os = "windows"))]
        let own_debug = match crate::va_live::MESA_DEBUG {
            (name, value) if std::env::var_os(name).is_some_and(|v| v == value) => name,
            _ => "",
        };
        #[cfg(not(target_os = "windows"))]
        let spawned = Command::new("steam")
            .arg(&uri)
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD")
            .env_remove(own_debug)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .or_else(|_| {
                Command::new("xdg-open")
                    .arg(&uri)
                    .env_remove("LD_LIBRARY_PATH")
                    .env_remove("LD_PRELOAD")
                    .env_remove(own_debug)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            })
            .with_context(|| format!("Failed to launch {uri} via steam or xdg-open"))?;

        self.record_launch_nonce(nonce);

        // Detach child cleanly (reap in tiny background waiter so no zombie accumulates)
        std::thread::spawn(move || {
            let mut child = spawned;
            let _ = child.wait();
        });

        Ok(format!("Launching {name}"))
    }

    fn record_launch_nonce(&mut self, nonce: [u8; 16]) {
        self.recent_launch_nonces.push(nonce);
        if self.recent_launch_nonces.len() > 32 {
            self.recent_launch_nonces.remove(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_vdf_last_played() {
        let sample = r#"
        "UserLocalConfigStore"
        {
            "Software"
            {
                "Valve"
                {
                    "Steam"
                    {
                        "apps"
                        {
                            "730"
                            {
                                "Cloud"
                                {
                                    "last_sync_state" "synchronized"
                                }
                                "LastPlayed" "1796483749"
                            }
                            "427520"
                            {
                                "LastPlayed" "1789563243"
                            }
                        }
                    }
                }
            }
        }
        "#;
        let root = parse_vdf(sample);
        let apps = root
            .get_ci("UserLocalConfigStore")
            .unwrap()
            .get_ci("Software")
            .unwrap()
            .get_ci("Valve")
            .unwrap()
            .get_ci("Steam")
            .unwrap()
            .get_ci("apps")
            .unwrap();
        assert_eq!(apps.get_ci("730").unwrap().get_str_ci("LastPlayed"), Some("1796483749"));
        assert_eq!(apps.get_ci("427520").unwrap().get_str_ci("LastPlayed"), Some("1789563243"));
    }

    #[test]
    fn filters_steam_runtimes_keeps_games() {
        assert!(is_non_game_tool(1493710, "Proton Experimental"));
        assert!(is_non_game_tool(1628350, "Steam Linux Runtime 3.0 (sniper)"));
        assert!(is_non_game_tool(228980, "Steamworks Common Redistributables"));
        assert!(!is_non_game_tool(730, "Counter-Strike 2"));
        assert!(!is_non_game_tool(620, "Portal 2"));
        assert!(!is_non_game_tool(427520, "Factorio"));
    }

    #[test]
    fn parses_binary_shortcuts_vdf_and_game_id64() {
        let mut buf = Vec::new();
        buf.push(0x00);
        buf.extend_from_slice(b"shortcuts\0");
        buf.push(0x00);
        buf.extend_from_slice(b"0\0");
        buf.push(0x02);
        buf.extend_from_slice(b"appid\0");
        buf.extend_from_slice(&4094547177u32.to_le_bytes());
        buf.push(0x01);
        buf.extend_from_slice(b"appname\0Grand Theft Auto VI\0");
        buf.push(0x02);
        buf.extend_from_slice(b"LastPlayTime\0");
        buf.extend_from_slice(&1796656445u32.to_le_bytes());
        buf.push(0x08);
        buf.push(0x08);

        let parsed = parse_shortcuts_vdf(&buf, std::time::UNIX_EPOCH);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].app_id, 4094547177);
        assert_eq!(parsed[0].name, "Grand Theft Auto VI");
        assert_eq!(parsed[0].last_played, 1796656445);
        assert_eq!(((parsed[0].app_id as u64) << 32) | 0x0200_0000, 17585946217177677824);
    }

    #[test]
    fn vdf_handles_quoted_braces_bom_and_extra_binary_tags() {
        let text =
            "\u{FEFF}\"AppState\"\n{\n  \"bind\" \"}\"\n  \"open\" \"{\"\n  \"appid\" \"42\"\n}\n";
        let root = parse_vdf(text);
        let state = root
            .get_ci("AppState")
            .expect("BOM must not break root key");
        assert_eq!(state.get_str_ci("bind"), Some("}"));
        assert_eq!(state.get_str_ci("open"), Some("{"));
        assert_eq!(state.get_str_ci("appid"), Some("42"));

        // Binary VDF with float (0x03), wstring (0x05), and int64 (0x0A) before a second shortcut.
        let mut buf = Vec::new();
        buf.push(0x00);
        buf.extend_from_slice(b"shortcuts\0");
        buf.push(0x00);
        buf.extend_from_slice(b"0\0");
        buf.push(0x03);
        buf.extend_from_slice(b"scale\0");
        buf.extend_from_slice(&1.5f32.to_le_bytes());
        buf.push(0x05);
        buf.extend_from_slice(b"wstr\0");
        buf.extend_from_slice(&[b'A', 0, 0, 0]);
        buf.push(0x0A);
        buf.extend_from_slice(b"ts64\0");
        buf.extend_from_slice(&123i64.to_le_bytes());
        buf.push(0x01);
        buf.extend_from_slice(b"AppName\0First\0");
        buf.push(0x08);
        buf.push(0x00);
        buf.extend_from_slice(b"1\0");
        buf.push(0x01);
        buf.extend_from_slice(b"AppName\0Second\0");
        buf.push(0x08);
        buf.push(0x08);

        let parsed = parse_shortcuts_vdf(&buf, std::time::UNIX_EPOCH);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "First");
        assert_eq!(parsed[1].name, "Second");
    }

    #[test]
    fn shortcut_icon_fallback_only_accepts_supported_image_formats() {
        let dir =
            std::env::temp_dir().join(format!("streamdeck-steam-icon-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let png = dir.join("game.png");
        let ico = dir.join("game.ico");
        std::fs::write(&png, b"fake").unwrap();
        std::fs::write(&ico, b"fake").unwrap();

        let mut buf = Vec::new();
        buf.push(0x00);
        buf.extend_from_slice(b"shortcuts\0");
        for (i, (name, icon)) in [("PngGame", &png), ("IcoGame", &ico)]
            .into_iter()
            .enumerate()
        {
            buf.push(0x00);
            buf.extend_from_slice(format!("{i}\0").as_bytes());
            buf.push(0x01);
            buf.extend_from_slice(b"AppName\0");
            buf.extend_from_slice(name.as_bytes());
            buf.push(0);
            buf.push(0x01);
            buf.extend_from_slice(b"icon\0");
            buf.extend_from_slice(icon.to_string_lossy().as_bytes());
            buf.push(0);
            buf.push(0x08);
        }
        buf.push(0x08);

        let parsed = parse_shortcuts_vdf(&buf, std::time::UNIX_EPOCH);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].icon.as_deref(), Some(png.as_path()));
        assert_eq!(parsed[1].icon, None);
    }

    /// Runs `f` on a thread with a small stack, as a parser would see it deep inside the host.
    fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .expect("the parser overflowed its stack")
    }

    #[test]
    fn deeply_nested_text_vdf_stops_instead_of_overflowing_the_stack() {
        for depth in [2_000, 100_000] {
            let parsed = on_small_stack(move || parse_vdf(&"{".repeat(depth)));
            assert!(parsed.as_map().is_some_and(|m| m.is_empty()));
        }
        // Keys at every level, and what comes before the deep part still counts.
        let text = format!("\"AppState\" {{ \"appid\" \"10\" {} }}", "\"k\" {".repeat(100_000));
        let parsed = on_small_stack(move || parse_vdf(&text));
        let state = parsed.get_ci("AppState").expect("AppState");
        assert_eq!(state.get_str_ci("appid"), Some("10"));
        // Nesting well within the limit is parsed in full.
        let text = format!("{}\"leaf\" \"1\"{}", "\"k\" {".repeat(MAX_VDF_DEPTH - 1), "}".repeat(MAX_VDF_DEPTH - 1));
        let mut node = parse_vdf(&text);
        for _ in 0..MAX_VDF_DEPTH - 1 {
            node = node.get_ci("k").expect("level").clone();
        }
        assert_eq!(node.get_str_ci("leaf"), Some("1"));
    }

    #[test]
    fn deeply_nested_binary_vdf_stops_instead_of_overflowing_the_stack() {
        for depth in [2_000, 100_000] {
            let data: Vec<u8> = [0x00, b'k', 0].repeat(depth);
            let shortcuts = on_small_stack(move || parse_shortcuts_vdf(&data, std::time::UNIX_EPOCH));
            assert!(shortcuts.is_empty());
        }
        let mut data = vec![0x00];
        data.extend_from_slice(b"shortcuts\0");
        data.extend_from_slice(&[0x00, b'k', 0].repeat(100_000));
        let mut pos = 0;
        let parsed = on_small_stack(move || {
            let map = parse_binary_vdf_map(&data, &mut pos, 0);
            (map.len(), pos == data.len())
        });
        assert_eq!(parsed, (1, true), "the rest of the file is skipped, not parsed");
    }

    #[test]
    fn covers_are_only_looked_up_for_apps_of_the_scan() {
        let root = std::env::temp_dir().join(format!("streamdeck-steam-covers-{}", std::process::id()));
        let grid = root.join("userdata/1/config/grid");
        std::fs::create_dir_all(&grid).unwrap();
        image::RgbImage::from_pixel(40, 60, image::Rgb([200, 30, 30]))
            .save(grid.join("4242p.png"))
            .unwrap();
        // Larger than any real cover; sparse, so it costs nothing to make.
        std::fs::File::create(grid.join("4343p.jpg"))
            .unwrap()
            .set_len(MAX_COVER_FILE_BYTES + 1)
            .unwrap();
        let mut lib = SteamLibrary {
            steam_roots: vec![root.clone()],
            cover_paths: HashMap::new(),
            cover_jpeg_cache: HashMap::new(),
            app_names: HashMap::new(),
            install_dirs: HashMap::new(),
            exe_hints: HashMap::new(),
            non_steam_ids: HashSet::new(),
            recent_launch_nonces: Vec::new(),
        };

        // Its art is on disk, but the app is not in the library: no search, nothing cached.
        assert!(lib.get_cover_jpeg(4242).is_none());
        assert!(lib.get_cover_jpeg(u32::MAX).is_none());
        assert!(lib.cover_jpeg_cache.is_empty());

        std::fs::write(grid.join("4242_hero.jpg"), b"landscape fallback").unwrap();
        lib.cover_paths = index_custom_grid_art(&lib.steam_roots);
        assert_eq!(lib.cover_paths[&4242], grid.join("4242p.png"));
        lib.app_names.insert(4242, "Known".into());
        lib.app_names.insert(4343, "Huge cover".into());
        let jpeg = lib.get_cover_jpeg(4242).expect("cover of a known app").to_vec();
        let thumb = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (COVER_W, COVER_H));
        assert!(lib.get_cover_jpeg(4343).is_none(), "an oversized file was decoded");

        image::RgbImage::from_pixel(48, 60, image::Rgb([0, 100, 200])).save(grid.join("4242p.png")).unwrap();
        let updated = lib.get_cover_jpeg(4242).unwrap().to_vec();
        assert_ne!(updated, jpeg);
        // Change only the timestamp, with a failed decode cached under the old timestamp.
        lib.cover_jpeg_cache.get_mut(&4242).unwrap().1 = None;
        std::fs::File::options()
            .write(true)
            .open(grid.join("4242p.png"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
        assert_eq!(lib.get_cover_jpeg(4242).unwrap(), updated);

        // A full cache makes room instead of growing.
        let cached = lib.cover_jpeg_cache[&4242].0.clone();
        lib.cover_jpeg_cache.clear();
        for id in 0..MAX_CACHED_COVERS as u32 {
            lib.cover_jpeg_cache.insert(100_000 + id, (cached.clone(), None));
        }
        assert!(lib.get_cover_jpeg(4242).is_some());
        assert_eq!(lib.cover_jpeg_cache.len(), MAX_CACHED_COVERS);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_steam_env_appids_and_shortcuts() {
        assert_eq!(parse_steam_env_appid(b"HOME=/home/pc\0SteamAppId=730\0"), Some(730));
        assert_eq!(parse_steam_env_appid(b"FOO=bar\0SteamGameId=427520\0"), Some(427520));
        let shortcut_id = 4_094_547_177u32;
        let game_id64 = ((shortcut_id as u64) << 32) | 0x0200_0000;
        let env = format!("PATH=/usr/bin\0SteamGameId={game_id64}\0");
        assert_eq!(parse_steam_env_appid(env.as_bytes()), Some(shortcut_id));
        assert_eq!(parse_steam_env_appid(b"SteamAppId=0\0SteamGameId=notanumber\0"), None);
        assert_eq!(parse_steam_env_appid(b"TERM=xterm\0"), None);
    }

    #[test]
    fn parses_proc_stat_ppid_and_descendant_trees() {
        assert_eq!(parse_proc_stat_ppid("1234 (My Game (64-bit)) S 500 1 2"), Some(('S', 500)));
        assert_eq!(parse_proc_stat_ppid("99 (zombie) Z 1 2 3"), Some(('Z', 1)));
        assert_eq!(parse_proc_stat_ppid("malformed"), None);

        let roots: HashSet<u32> = [10].into_iter().collect();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        children.insert(10, vec![20, 21]);
        children.insert(20, vec![30]);
        children.insert(99, vec![100]);
        let tree = collect_descendants(&roots, &children);
        assert_eq!(tree, [10, 20, 21, 30].into_iter().collect());
        assert!(is_steam_launcher_comm("steamwebhelper"));
        assert!(is_steam_launcher_comm("Steam"));
        assert!(!is_steam_launcher_comm("GTA5.exe"));
    }

    #[test]
    fn shared_and_wrapper_directories_are_never_app_hints() {
        for dir in [
            "/",
            "/usr",
            "/usr/bin",
            "/usr/local/bin",
            "/bin",
            "/sbin",
            "/opt",
            "/home",
            "/home/gamer",
            "/var",
            "/etc",
            "/tmp",
            r"C:\",
            r"C:\Windows",
            r"C:\Program Files",
            r"C:\Program Files (x86)",
        ] {
            assert!(shortcut_install_dir(Some(Path::new(dir)), None).is_none(), "{dir}");
        }
        for wrapper in ["flatpak", "wine", "proton", "bash", "sh", "env", "python2.7", "python3.12"] {
            let path = PathBuf::from("/custom/wrappers").join(wrapper);
            assert!(shortcut_install_dir(path.parent(), Some(&path)).is_none());
            assert!(shortcut_install_dir(None, Some(&path)).is_none());
        }
        let mut app = AppLaunchInfo {
            app_id: 1,
            name: "Foo".into(),
            is_non_steam: true,
            install_dir: Some("/usr/bin".into()),
            exe_hint: Some("/usr/bin/flatpak".into()),
        };
        assert!(!path_matches_app("/usr/bin/other", &app));
        app.install_dir = Some("/games/Foo".into());
        assert!(path_matches_app("wine\0/games/Foo/main.exe\0", &app));
        assert!(!path_matches_app("/games/Foo2/main.exe", &app));
        assert!(!path_matches_app("/else/games/Foo/main.exe", &app));
        app.exe_hint = Some("/games/Foo/main.exe".into());
        assert!(!path_matches_app("/games/Foo2/main.exe", &app));
        assert!(!path_matches_app("wine\0/games/Foo Bar/main.exe\0", &app));
    }

    #[test]
    fn matches_app_paths_without_generic_wrappers() {
        let app = AppLaunchInfo {
            app_id: 1,
            name: "Cool Game".into(),
            is_non_steam: true,
            install_dir: Some(PathBuf::from("/games/CoolGame")),
            exe_hint: Some(PathBuf::from("/usr/bin/bash")),
        };
        assert!(path_matches_app("/games/CoolGame/bin/game.exe", &app));
        assert!(!path_matches_app("/usr/bin/bash", &app));
        let real = AppLaunchInfo {
            exe_hint: Some(PathBuf::from("/opt/other/MyCoolGame.exe")),
            ..app
        };
        assert!(path_matches_app("Z:\\opt\\other\\MyCoolGame.exe -dx12", &real));
    }
}
