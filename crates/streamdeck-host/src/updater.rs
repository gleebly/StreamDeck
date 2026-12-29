//! Background release checks, verified installation, and the client binary served over LAN OTA.

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::fs::{self, File};
use std::io::Read;
#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};
use streamdeck_proto::updater::{
    ExpectedHash, ReleaseInfo, SemVer, UpdateComponent, UpdateTarget, apply_binary_update,
    blake3_file, download_verified_binary, fetch_latest_release, fetch_text_url,
    parse_checksums_file, select_asset_for, select_checksum_asset,
    validate_executable_magic,
};

#[cfg(target_os = "linux")]
use streamdeck_proto::updater::sha256_file;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const STARTUP_DELAY: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_CHECKSUM_BYTES: usize = 1024 * 1024;
pub const MAX_OTA_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Serialize, Clone, Debug)]
pub struct HostUpdateStatus {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub state: String,
    pub source: Option<String>,
    pub release_notes: Option<String>,
    pub release_url: Option<String>,
    pub ota_client_version: Option<String>,
    pub ota_client_ready: bool,
    pub last_checked_unix: u64,
    pub error: Option<String>,
}

impl Default for HostUpdateStatus {
    fn default() -> Self {
        Self {
            current_version: VERSION.into(),
            latest_version: None,
            update_available: false,
            state: "idle".into(),
            source: None,
            release_notes: None,
            release_url: None,
            ota_client_version: None,
            ota_client_ready: false,
            last_checked_unix: 0,
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OtaClientInfo {
    pub version: String,
    #[cfg(any(target_os = "linux", test))]
    pub path: PathBuf,
    pub size: u64,
    pub blake3: [u8; 32],
}

#[derive(Default)]
struct OtaCache {
    paths: [Option<PathBuf>; 2],
    entries: [Option<CachedBinary>; 2],
}

struct CachedBinary {
    modified: SystemTime,
    size: u64,
    blake3: Option<[u8; 32]>,
}

impl OtaCache {
    fn open(&mut self) -> Option<(OtaClientInfo, File)> {
        for (path, cached) in self.paths.iter().zip(&mut self.entries) {
            let Some(path) = path else { continue };
            let Some((file, metadata)) = open_binary(path) else {
                *cached = None;
                continue;
            };
            let size = metadata.len();
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            if !cached
                .as_ref()
                .is_some_and(|entry| entry.modified == modified && entry.size == size)
            {
                // Hash the open file, so an atomic replacement cannot mix metadata and bytes.
                #[cfg(target_os = "linux")]
                let binary_path = fd_path(&file);
                #[cfg(not(target_os = "linux"))]
                let binary_path = path.to_path_buf();
                let blake3 = validate_executable_magic(&binary_path)
                    .and_then(|()| blake3_file(&binary_path))
                    .ok();
                if !file.metadata().is_ok_and(|after| {
                    after.len() == size && after.modified().ok() == Some(modified)
                }) {
                    *cached = None;
                    continue;
                }
                *cached = Some(CachedBinary {
                    modified,
                    size,
                    blake3,
                });
            }
            let Some(blake3) = cached.as_ref().and_then(|entry| entry.blake3) else {
                continue;
            };
            let version = read_small_text(&path.with_extension("version"), 128)
                .filter(|version| SemVer::parse(version.trim()).is_ok())
                .map_or_else(|| VERSION.to_string(), |version| version.trim().to_owned());
            return Some((
                OtaClientInfo {
                    version,
                    #[cfg(any(target_os = "linux", test))]
                    path: path.clone(),
                    size,
                    blake3,
                },
                file,
            ));
        }
        None
    }
}

fn open_binary(path: &Path) -> Option<(File, fs::Metadata)> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    // Avoid blocking on a FIFO accidentally placed in an update directory.
    #[cfg(unix)]
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    #[cfg(not(unix))]
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && (4..=MAX_OTA_BYTES).contains(&metadata.len()))
        .then_some((file, metadata))
}

#[cfg(target_os = "linux")]
fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

struct Shared {
    state: Mutex<UpdateState>,
    wake: Condvar,
    ota: Mutex<OtaCache>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, UpdateState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn ota(&self) -> MutexGuard<'_, OtaCache> {
        self.ota.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn open_ota_client(&self) -> Option<(OtaClientInfo, File)> {
        let mut ota = self.ota();
        let client = ota.open();
        let mut state = self.state();
        state.status.ota_client_ready = client.is_some();
        state.status.ota_client_version = client.as_ref().map(|(info, _)| info.version.clone());
        client
    }
}

#[derive(Default)]
struct UpdateState {
    status: HostUpdateStatus,
    auto_update: bool,
    streams: usize,
    shutdown: bool,
    check_pending: bool,
    download_pending: bool,
    apply_pending: Option<ApplyMode>,
    release: Option<Arc<ReleaseInfo>>,
    staged: Option<StagedUpdate>,
    installed: Option<SemVer>,
    notified: std::collections::HashSet<String>,
}

impl UpdateState {
    fn transition(&mut self, state: &str) {
        self.status.state = state.into();
        self.status.error = None;
    }

    fn fail(&mut self, error: anyhow::Error) {
        log::warn!("Host update: {error:#}");
        self.status.state = "error".into();
        self.status.error = Some(format!("{error:#}"));
    }

    fn request_check(&mut self) {
        if self.status.state == "checking" {
            return;
        }
        self.check_pending = true;
        if !matches!(self.status.state.as_str(), "downloading" | "applying") {
            self.transition("checking");
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyMode {
    Automatic,
    Manual,
}

/// Tracks an active or starting stream through teardown. The update worker and both stream types
/// take the same lock before committing to start, so installation cannot race a new connection.
pub struct StreamPermit(Arc<Shared>);

impl Drop for StreamPermit {
    fn drop(&mut self) {
        self.0.state().streams -= 1;
        self.0.wake.notify_one();
    }
}

pub struct HostUpdater {
    shared: Arc<Shared>,
}

#[cfg(test)]
fn file_url(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut url = String::from(if path.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/:-._~".contains(&b) {
            url.push(char::from(b));
        } else {
            url.push('%');
            url.push_str(&streamdeck_proto::updater::hex_encode(&[b]));
        }
    }
    url
}

impl HostUpdater {
    pub fn new(auto_update: bool, live: bool) -> Result<Self> {
        let exe = std::env::current_exe().ok();
        #[cfg(target_os = "windows")]
        let (updates, desktop) = {
            let updates = nonempty_env("LOCALAPPDATA")
                .or_else(|| nonempty_env("USERPROFILE"))
                .map(|base| base.join("streamdeck/updates"));
            let desktop = exe
                .as_deref()
                .and_then(Path::parent)
                .map(|dir| dir.join("streamdeck-desktop.exe"));
            (updates, desktop)
        };
        #[cfg(not(target_os = "windows"))]
        let (updates, desktop) = {
            let home = nonempty_env("HOME");
            let updates = nonempty_env("XDG_DATA_HOME")
                .or_else(|| home.as_ref().map(|home| home.join(".local/share")))
                .map(|base| base.join("streamdeck/updates"));
            let desktop = home.map(|home| home.join(".local/bin/streamdeck-desktop"));
            (updates, desktop)
        };
        let worker = Worker {
            release_url: None,
            exe,
            desktop,
            updates,
            periodic: live && !cfg!(test),
            #[cfg(target_os = "linux")]
            runtime: tokio::runtime::Handle::try_current().ok(),
        };
        Self::start(auto_update, worker)
    }

    #[cfg(test)]
    pub(crate) fn test_at(dir: &Path, release_file: Option<&Path>) -> Self {
        Self::start(
            false,
            Worker {
                release_url: release_file.map(file_url),
                exe: Some(dir.join("streamdeck-host")),
                desktop: None,
                updates: Some(dir.join("updates")),
                periodic: false,
                #[cfg(target_os = "linux")]
                runtime: None,
            },
        )
        .unwrap()
    }

    fn start(auto_update: bool, worker: Worker) -> Result<Self> {
        let paths = [
            worker
                .updates
                .as_ref()
                .map(|dir| dir.join("streamdeck-client")),
            worker
                .exe
                .as_ref()
                .map(|path| path.with_file_name("streamdeck-client")),
        ];
        let shared = Arc::new(Shared {
            state: Mutex::new(UpdateState {
                auto_update,
                ..UpdateState::default()
            }),
            wake: Condvar::new(),
            ota: Mutex::new(OtaCache {
                paths,
                ..OtaCache::default()
            }),
        });
        let state = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("ds-updater".into())
            .spawn(move || worker.run(&state))
            .context("starting the host updater thread")?;
        Ok(Self { shared })
    }

    pub fn status(&self) -> HostUpdateStatus {
        self.ota_client_info();
        self.release_status()
    }

    pub fn release_status(&self) -> HostUpdateStatus {
        self.shared.state().status.clone()
    }

    pub fn ota_client_info(&self) -> Option<OtaClientInfo> {
        self.open_ota_client().map(|(info, _)| info)
    }

    pub fn open_ota_client(&self) -> Option<(OtaClientInfo, File)> {
        self.shared.open_ota_client()
    }

    pub fn set_auto_update(&self, auto_update: bool) {
        let mut state = self.shared.state();
        if state.auto_update == auto_update {
            return;
        }
        state.auto_update = auto_update;
        if auto_update
            && state.release.is_some()
            && state.staged.is_none()
            && state.status.state != "downloading"
        {
            state.download_pending = true;
        } else if !auto_update {
            if state.apply_pending == Some(ApplyMode::Automatic) {
                state.apply_pending = None;
            }
            if state.apply_pending != Some(ApplyMode::Manual) {
                state.download_pending = false;
            }
        }
        self.shared.wake.notify_one();
    }

    pub fn check_now(&self) -> HostUpdateStatus {
        let mut state = self.shared.state();
        state.request_check();
        self.shared.wake.notify_one();
        state.status.clone()
    }

    pub fn apply_now(&self, is_streaming: bool) -> Result<HostUpdateStatus> {
        let mut state = self.shared.state();
        ensure!(
            !is_streaming && state.streams == 0,
            "Wait until active streams finish before applying an update"
        );
        if state.status.state == "applying" {
            return Ok(state.status.clone());
        }
        state.apply_pending = Some(ApplyMode::Manual);
        if state.staged.is_some() && state.status.state != "checking" {
            state.transition("ready");
        } else if state.staged.is_none() && state.release.is_some() {
            if !matches!(state.status.state.as_str(), "downloading" | "checking") {
                state.download_pending = true;
            }
        } else if state.release.is_none() {
            state.request_check();
        }
        self.shared.wake.notify_one();
        Ok(state.status.clone())
    }

    pub fn apply_if_ready(&self, is_streaming: bool) -> Result<bool> {
        let mut state = self.shared.state();
        if is_streaming || state.streams > 0 || state.status.state != "ready" || !state.auto_update
        {
            return Ok(false);
        }
        state.apply_pending.get_or_insert(ApplyMode::Automatic);
        self.shared.wake.notify_one();
        Ok(true)
    }

    pub fn maybe_auto_apply(&self, is_streaming: bool) {
        if let Err(error) = self.apply_if_ready(is_streaming) {
            log::warn!("Host update: {error:#}");
        }
    }

    pub fn begin_stream(&self) -> Option<StreamPermit> {
        let mut state = self.shared.state();
        if state.status.state == "applying" {
            return None;
        }
        state.streams += 1;
        Some(StreamPermit(Arc::clone(&self.shared)))
    }
}

impl Drop for HostUpdater {
    fn drop(&mut self) {
        self.shared.state().shutdown = true;
        self.shared.wake.notify_one();
    }
}

struct Worker {
    release_url: Option<String>,
    exe: Option<PathBuf>,
    desktop: Option<PathBuf>,
    updates: Option<PathBuf>,
    periodic: bool,
    #[cfg(target_os = "linux")]
    runtime: Option<tokio::runtime::Handle>,
}

enum Work {
    Check,
    Notify(String),
    Download(Arc<ReleaseInfo>),
    Apply(StagedUpdate),
}

impl Worker {
    fn run(&self, shared: &Shared) {
        let mut next_check = self.periodic.then(|| Instant::now() + STARTUP_DELAY);
        shared.open_ota_client();
        while let Some(work) = self.next_work(shared, next_check) {
            match work {
                Work::Check => {
                    self.check(shared);
                    next_check = self.periodic.then(|| Instant::now() + CHECK_INTERVAL);
                }
                Work::Notify(version) => self.notify(version),
                Work::Download(release) => {
                    let result = self.download(shared, &release);
                    let mut state = shared.state();
                    match result {
                        Ok(staged) => {
                            state.staged = Some(staged);
                            state.transition("ready");
                        }
                        Err(error) => {
                            state.apply_pending = None;
                            state.download_pending = false;
                            state.fail(error);
                        }
                    }
                }
                Work::Apply(staged) => {
                    let result = self.install(&staged);
                    let mut state = shared.state();
                    match result {
                        Ok(restarting) => {
                            state.installed =
                                state.release.take().map(|release| release.version.clone());
                            state.status.update_available = false;
                            // A service restart is queued. Leave the stream gate closed until it happens.
                            if restarting {
                                return;
                            }
                            state.transition("idle");
                        }
                        Err(error) => {
                            state.staged = Some(staged);
                            state.fail(error);
                        }
                    }
                }
            }
        }
    }

    fn next_work(&self, shared: &Shared, next_check: Option<Instant>) -> Option<Work> {
        let mut state = shared.state();
        loop {
            if state.shutdown {
                return None;
            }
            if state.check_pending || next_check.is_some_and(|at| Instant::now() >= at) {
                state.check_pending = false;
                state.transition("checking");
                return Some(Work::Check);
            }
            if state.streams == 0
                && state.apply_pending.is_some()
                && state.status.state == "ready"
                && let Some(staged) = state.staged.take()
            {
                state.apply_pending = None;
                state.transition("applying");
                return Some(Work::Apply(staged));
            }
            if state.download_pending
                && let Some(release) = state.release.clone()
            {
                state.download_pending = false;
                state.transition("downloading");
                return Some(Work::Download(release));
            }
            if !state.auto_update
                && let Some(release) = &state.release
            {
                let version = release.version.to_string();
                if state.notified.insert(version.clone()) {
                    return Some(Work::Notify(version));
                }
            }
            state = match next_check {
                Some(at) => {
                    shared
                        .wake
                        .wait_timeout(state, at.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(|err| err.into_inner())
                        .0
                }
                None => shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(|err| err.into_inner()),
            };
        }
    }

    fn check(&self, shared: &Shared) {
        let result = fetch_latest_release(self.release_url.as_deref());
        let mut state = shared.state();
        state.status.last_checked_unix = crate::now_unix();
        let mut release = match result {
            Ok(release) => release,
            Err(error) => {
                state.apply_pending = None;
                state.download_pending = false;
                state.fail(error);
                return;
            }
        };
        let current = SemVer::parse(VERSION).expect("Cargo package version is SemVer");
        let current = state.installed.as_ref().unwrap_or(&current);
        let version = release.version.to_string();
        let available = release.version.is_newer_than(current);
        release
            .assets
            .retain(|asset| !asset.name.ends_with(".tar.gz"));
        let local = self.release_url.is_some() || nonempty_env("STREAMDECK_UPDATE_URL").is_some();
        state.status.latest_version = Some(version);
        state.status.update_available = available;
        state.status.source = Some(if local { "local" } else { "github" }.into());
        state.status.release_notes = release
            .body
            .as_ref()
            .map(|notes| notes.trim().chars().take(600).collect());
        state.status.release_url.clone_from(&release.html_url);

        if state
            .release
            .as_ref()
            .is_none_or(|old| old.version != release.version)
            || !available
        {
            state.staged = None;
        }
        state.release = available.then(|| Arc::new(release));
        if !available {
            state.apply_pending = None;
            state.download_pending = false;
            state.transition("idle");
        } else if state.staged.is_some() {
            state.download_pending = false;
            state.transition("ready");
        } else {
            state.download_pending =
                state.auto_update || state.apply_pending == Some(ApplyMode::Manual);
            state.transition("available");
        }
    }

    fn notify(&self, version: String) {
        log::info!("StreamDeck {version} is available");
        #[cfg(target_os = "linux")]
        if let Some(runtime) = &self.runtime {
            runtime.spawn(async move {
                let body = format!("StreamDeck {version} is available");
                if let Err(error) = crate::web::notify("StreamDeck update", &body).await {
                    log::debug!("Could not show an update notification: {error:#}");
                }
            });
        }
    }

    fn download(&self, shared: &Shared, release: &ReleaseInfo) -> Result<StagedUpdate> {
        let target = UpdateTarget::current().context("host update target is unsupported")?;
        let updates = self
            .updates
            .as_deref()
            .context("no StreamDeck update directory")?;
        let stage = StageDir::new(updates)?;
        let checksums = ReleaseChecksums::fetch(release)?;
        let host = checksums.download(release, target, UpdateComponent::Host, &stage.0)?;
        let desktop = self
            .desktop
            .as_ref()
            .filter(|path| path.is_file())
            .map(|path| -> Result<_> {
                let binary =
                    checksums.download(release, target, UpdateComponent::Desktop, &stage.0)?;
                Ok((path.canonicalize()?, binary))
            })
            .transpose()?;
        let client = checksums.download(release, target, UpdateComponent::Client, &stage.0)?;
        ensure!(
            client.metadata()?.len() <= MAX_OTA_BYTES,
            "client binary exceeds the LAN OTA size limit"
        );
        let version = release.version.to_string();
        let mut ota = shared.ota();
        cache_client(&updates.join("streamdeck-client"), &client, &version)?;
        ota.entries[0] = None;
        drop(ota);
        shared.open_ota_client();
        Ok(StagedUpdate {
            _stage: stage,
            host,
            desktop,
        })
    }

    fn install(&self, staged: &StagedUpdate) -> Result<bool> {
        let host = self
            .exe
            .as_ref()
            .context("cannot find the running host executable")?;
        // current_exe points to the installed copy when this run was started from ~/.local/lib/streamdeck.
        if let Some((target, binary)) = &staged.desktop {
            apply_binary_update(target, binary).context("install desktop companion update")?;
        }
        if let Err(error) = apply_binary_update(host, &staged.host).context("install host update") {
            if let Some((target, _)) = &staged.desktop {
                restore_binary(target)
                    .context(format!("rollback desktop companion after {error:#}"))?;
            }
            return Err(error);
        }
        if !cfg!(test) && restart_service() {
            return Ok(true);
        }
        log::info!("StreamDeck update installed. Restart the host to start using it.");
        Ok(false)
    }
}

struct StageDir(PathBuf);

impl StageDir {
    fn new(parent: &Path) -> Result<Self> {
        fs::create_dir_all(parent)?;
        let path = parent.join(format!(".stage-{:016x}", rand::random::<u64>()));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct StagedUpdate {
    _stage: StageDir,
    host: PathBuf,
    desktop: Option<(PathBuf, PathBuf)>,
}

struct ReleaseChecksums {
    sha256: Vec<(String, String)>,
    blake3: Vec<(String, String)>,
}

impl ReleaseChecksums {
    fn fetch(release: &ReleaseInfo) -> Result<Self> {
        let sums = |name| -> Result<_> {
            let Some(asset) = select_checksum_asset(release, &[name]) else {
                return Ok(Vec::new());
            };
            let text = fetch_text_url(
                &asset.browser_download_url,
                MAX_CHECKSUM_BYTES,
                &[],
                false,
                None,
            )?;
            Ok(parse_checksums_file(&text))
        };
        let sha256 = sums("SHA256SUMS")?;
        let blake3 = sums("BLAKE3SUMS")?;
        ensure!(
            !sha256.is_empty() || !blake3.is_empty(),
            "release has no usable binary checksums"
        );
        Ok(Self { sha256, blake3 })
    }

    fn download(
        &self,
        release: &ReleaseInfo,
        target: UpdateTarget,
        component: UpdateComponent,
        dest: &Path,
    ) -> Result<PathBuf> {
        let asset = select_asset_for(release, component, target).with_context(|| {
            format!(
                "release has no {} binary for {}",
                component.binary_name(),
                target.as_str()
            )
        })?;
        let sha = self
            .sha256
            .iter()
            .find(|(_, name)| name == &asset.name)
            .map(|(hash, _)| ExpectedHash::from_hex_sha256(hash))
            .transpose()?;
        let blake = self
            .blake3
            .iter()
            .find(|(_, name)| name == &asset.name)
            .map(|(hash, _)| ExpectedHash::from_hex_blake3(hash))
            .transpose()?;
        let expected = sha
            .or(blake)
            .with_context(|| format!("no checksum for {}", asset.name))?;
        let path = dest.join(component.binary_name());
        download_verified_binary(&asset.browser_download_url, &path, expected, &[], None)
            .with_context(|| format!("download and verify {}", asset.name))?;
        ensure!(
            path.metadata()?.len() == asset.size,
            "release size mismatch for {}",
            asset.name
        );
        if let (Some(_), Some(ExpectedHash::Blake3(hash))) = (sha, blake) {
            ensure!(
                blake3_file(&path)? == hash,
                "BLAKE3 checksum mismatch for {}",
                asset.name
            );
        }
        Ok(path)
    }
}

fn cache_client(target: &Path, staged: &Path, version: &str) -> Result<()> {
    let had_client = target.exists();
    apply_binary_update(target, staged).context("cache the verified client binary")?;
    if let Err(error) =
        crate::devices::write_private_atomic(&target.with_extension("version"), version.as_bytes())
    {
        if had_client {
            restore_binary(target).context(format!("rollback OTA client cache after {error:#}"))?;
        } else {
            fs::remove_file(target).context("remove client with unpublished version metadata")?;
        }
        return Err(error).context("publish OTA client version");
    }
    Ok(())
}

fn restore_binary(target: &Path) -> Result<()> {
    let mut backup = target.as_os_str().to_os_string();
    backup.push(if cfg!(windows) { ".old" } else { ".prev" });
    #[cfg(windows)]
    match fs::remove_file(target) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::rename(&backup, target)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn restart_service() -> bool {
    const UNIT: &str = "streamdeck-host";
    let pid = Command::new("systemctl")
        .args(["--user", "show", "--property=MainPID", "--value", UNIT])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|pid| pid.trim().parse::<u32>().ok());
    if pid != Some(std::process::id()) {
        return false;
    }
    Command::new("systemctl")
        .args(["--user", "restart", "--no-block", UNIT])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(target_os = "linux"))]
fn restart_service() -> bool {
    false
}

fn nonempty_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn read_small_text(path: &Path, limit: u64) -> Option<String> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

/// Fingerprint the first PEM certificate, which is the leaf presented by the web server.
#[cfg(target_os = "linux")]
pub fn cert_sha256(config_dir: &Path) -> Option<[u8; 32]> {
    let pem = read_small_text(&config_dir.join("web-cert.pem"), 64 * 1024)?;
    let (_, pem) = pem.split_once("-----BEGIN CERTIFICATE-----")?;
    let (encoded, _) = pem.split_once("-----END CERTIFICATE-----")?;
    let der = decode_base64(encoded)?;
    // The shared SHA-256 API takes a path. Keep the decoded certificate in an anonymous file.
    // SAFETY: the literal is NUL-terminated and a successful call returns an owned descriptor.
    let fd = unsafe { libc::memfd_create(c"streamdeck-cert".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    // SAFETY: memfd_create returned a fresh descriptor and File will close it.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(&der).ok()?;
    sha256_file(&fd_path(&file)).ok()
}

#[cfg(target_os = "linux")]
fn decode_base64(encoded: &str) -> Option<Vec<u8>> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let encoded: Vec<_> = encoded
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let (blocks, remainder) = encoded.as_chunks::<4>();
    if blocks.is_empty() || !remainder.is_empty() {
        return None;
    }
    let mut decoded = Vec::with_capacity(blocks.len() * 3);
    for (index, &[a, b, c, d]) in blocks.iter().enumerate() {
        let (a, b) = (digit(a)?, digit(b)?);
        decoded.push((a << 2) | (b >> 4));
        let last = index + 1 == blocks.len();
        if last && c == b'=' && d == b'=' && b & 15 == 0 {
            break;
        }
        let c = digit(c)?;
        decoded.push((b << 4) | (c >> 2));
        if last && d == b'=' && c & 3 == 0 {
            break;
        }
        decoded.push((c << 6) | digit(d)?);
    }
    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(target_os = "linux")]
    use streamdeck_proto::updater::hex_encode;

    #[cfg(windows)]
    const TEST_MAGIC: &[u8] = b"MZ\x00\x00";
    #[cfg(not(windows))]
    const TEST_MAGIC: &[u8] = b"\x7fELF";

    fn fake_exe(label: &[u8]) -> Vec<u8> {
        [TEST_MAGIC, label].concat()
    }

    #[test]
    fn ota_prefers_the_cache_then_uses_the_sibling_and_reuses_hashes() {
        let stage = StageDir::new(&std::env::temp_dir()).unwrap();
        let updater = HostUpdater::test_at(&stage.0, None);
        let sibling = stage.0.join("streamdeck-client");
        let cached = stage.0.join("updates/streamdeck-client");
        fs::create_dir(cached.parent().unwrap()).unwrap();
        assert!(updater.ota_client_info().is_none());
        let sibling_bytes = fake_exe(b" sibling");
        fs::write(&sibling, &sibling_bytes).unwrap();
        fs::write(&cached, b"invalid cached file").unwrap();
        let info = updater.ota_client_info().unwrap();
        assert_eq!(info.path, sibling);
        assert_eq!(info.version, VERSION);
        assert_eq!(info.size, sibling_bytes.len() as u64);

        let first = fake_exe(b" cached");
        fs::write(&cached, &first).unwrap();
        fs::write(cached.with_extension("version"), "2.1.0\n").unwrap();
        let info = updater.ota_client_info().unwrap();
        assert_eq!(info.path, cached);
        assert_eq!(info.version, "2.1.0");
        assert_eq!(info.blake3, *blake3::hash(&first).as_bytes());
        let modified = cached.metadata().unwrap().modified().unwrap();
        let second = fake_exe(b" change");
        fs::write(&cached, &second).unwrap();
        let file = File::options().write(true).open(&cached).unwrap();
        // An unchanged cache key reuses its fingerprint, even if bytes were edited in place.
        file.set_modified(modified).unwrap();
        assert_eq!(updater.ota_client_info().unwrap().blake3, info.blake3);
        file.set_modified(modified + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            updater.ota_client_info().unwrap().blake3,
            *blake3::hash(&second).as_bytes()
        );
        file.set_len(MAX_OTA_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(updater.ota_client_info().unwrap().path, sibling);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cert_fingerprint_uses_der_and_rejects_invalid_pem() {
        let dir = StageDir::new(&std::env::temp_dir()).unwrap();
        let cert = dir.0.join("web-cert.pem");
        assert_eq!(cert_sha256(&dir.0), None);
        fs::write(
            &cert,
            "-----BEGIN CERTIFICATE-----\r\n YW\nJj\r\n-----END CERTIFICATE-----\r\n",
        )
        .unwrap();
        assert_eq!(
            hex_encode(&cert_sha256(&dir.0).unwrap()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(decode_base64("YQ=="), Some(b"a".to_vec()));
        assert_eq!(decode_base64("YWI="), Some(b"ab".to_vec()));
        for invalid in ["", "YWJ", "YX==", "YWL=", "YW==YQ==", "YW*=", "YWJj===="] {
            fs::write(
                &cert,
                format!("-----BEGIN CERTIFICATE-----\n{invalid}\n-----END CERTIFICATE-----"),
            )
            .unwrap();
            assert_eq!(cert_sha256(&dir.0), None, "{invalid}");
        }
    }

    #[test]
    fn apply_now_refuses_active_and_starting_streams() {
        let dir = StageDir::new(&std::env::temp_dir()).unwrap();
        let updater = HostUpdater::test_at(&dir.0, None);
        let error = updater.apply_now(true).unwrap_err().to_string();
        assert_eq!(
            error,
            "Wait until active streams finish before applying an update"
        );
        let starting = updater.begin_stream().unwrap();
        assert_eq!(updater.apply_now(false).unwrap_err().to_string(), error);
        assert!(!updater.apply_if_ready(false).unwrap());
        drop(starting);
        updater.shared.state().transition("applying");
        assert!(updater.begin_stream().is_none());
    }

    #[test]
    fn automatic_install_waits_for_every_stream_to_finish() {
        let dir = StageDir::new(&std::env::temp_dir()).unwrap();
        let updater = HostUpdater::test_at(&dir.0, None);
        let host = dir.0.join("streamdeck-host");
        let host_bytes = fake_exe(b" old host");
        fs::write(&host, &host_bytes).unwrap();
        let stage = StageDir::new(&dir.0).unwrap();
        let new_host = stage.0.join("streamdeck-host");
        let new_host_bytes = fake_exe(b" new host");
        fs::write(&new_host, &new_host_bytes).unwrap();
        {
            let mut state = updater.shared.state();
            state.staged = Some(StagedUpdate {
                _stage: stage,
                host: new_host,
                desktop: None,
            });
            state.transition("ready");
        }
        let deck = updater.begin_stream().unwrap();
        let browser = updater.begin_stream().unwrap();
        updater.set_auto_update(true);
        assert!(!updater.apply_if_ready(false).unwrap());
        drop(deck);
        assert!(!updater.apply_if_ready(false).unwrap());
        assert_eq!(fs::read(&host).unwrap(), host_bytes);
        drop(browser);
        assert!(updater.apply_if_ready(false).unwrap());

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let status = updater.release_status();
            if status.state == "idle" {
                break;
            }
            assert!(
                status.error.is_none() && Instant::now() < deadline,
                "{status:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read(&host).unwrap(), new_host_bytes);
        let backup = dir.0.join(if cfg!(windows) {
            "streamdeck-host.old"
        } else {
            "streamdeck-host.prev"
        });
        assert_eq!(fs::read(backup).unwrap(), host_bytes);
    }

    #[test]
    fn update_status_has_the_expected_json_fields_and_defaults() {
        assert_eq!(
            serde_json::to_value(HostUpdateStatus::default()).unwrap(),
            json!({
                "current_version": VERSION,
                "latest_version": null,
                "update_available": false,
                "state": "idle",
                "source": null,
                "release_notes": null,
                "release_url": null,
                "ota_client_version": null,
                "ota_client_ready": false,
                "last_checked_unix": 0,
                "error": null,
            })
        );
    }

    #[test]
    fn checks_a_local_release_asynchronously_in_notify_only_mode() {
        let dir = StageDir::new(&std::env::temp_dir()).unwrap();
        let file = dir.0.join("release.json");
        fs::write(
            &file,
            json!({
                "tag_name": "v99.0.0",
                "body": format!("  {}  ", "é".repeat(650)),
                "html_url": "https://example.com/release",
                "assets": [],
            })
            .to_string(),
        )
        .unwrap();
        let updater = HostUpdater::test_at(&dir.0, Some(&file));
        assert_eq!(updater.check_now().state, "checking");

        let deadline = Instant::now() + Duration::from_secs(3);
        let status = loop {
            let status = updater.release_status();
            if status.state != "checking" || Instant::now() >= deadline {
                break status;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.state, "available", "{status:?}");
        assert_eq!(status.source.as_deref(), Some("local"));
        assert_eq!(status.latest_version.as_deref(), Some("99.0.0"));
        assert!(status.update_available);
        assert!(status.last_checked_unix > 0);
        assert_eq!(status.release_notes.unwrap().chars().count(), 600);
        assert_eq!(
            status.release_url.as_deref(),
            Some("https://example.com/release")
        );
        assert!(status.error.is_none());
        assert!(!updater.apply_if_ready(false).unwrap());
    }
}
