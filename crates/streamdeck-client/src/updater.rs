//! Discovers and installs verified client updates on a worker thread.

use anyhow::{Context, Result, ensure};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use streamdeck_proto::PROTOCOL_VERSION;
use streamdeck_proto::packet::UpdateInfoReplyPayload;
use streamdeck_proto::updater::{
    ExpectedHash, ReleaseAsset, ReleaseInfo, SemVer, UpdateComponent, UpdateTarget,
    apply_binary_update, blake3_file, cleanup_stale_update_files, download_verified_binary,
    fetch_latest_release, fetch_text_url, hex_decode, make_device_auth_header,
    parse_checksums_file, select_asset_for, select_checksum_asset,
};

pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

// On Linux current_exe() follows /proc/self/exe to the old inode after replacement.
static EXE_PATH: OnceLock<PathBuf> = OnceLock::new();

fn executable_path() -> Result<&'static Path> {
    if let Some(path) = EXE_PATH.get() {
        return Ok(path);
    }
    let path = std::env::current_exe().context("Locating the client executable")?;
    Ok(EXE_PATH.get_or_init(|| path))
}

pub fn prepare() -> Result<()> {
    cleanup_stale_update_files(executable_path()?);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientUpdateSource {
    HostOta,
    GitHub,
}

impl ClientUpdateSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::HostOta => "LAN OTA",
            Self::GitHub => "GitHub",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ClientUpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        current: String,
    },
    Available {
        version: String,
        source: ClientUpdateSource,
        notes: Option<String>,
    },
    Downloading {
        version: String,
        source: ClientUpdateSource,
    },
    ReadyToRestart {
        version: String,
        source: ClientUpdateSource,
    },
    Error(String),
}

impl ClientUpdateState {
    pub fn action_label(&self) -> String {
        match self {
            Self::Idle => format!("Check (v{CLIENT_VERSION})"),
            Self::Error(_) => format!("Retry (v{CLIENT_VERSION})"),
            Self::Checking => "Checking…".into(),
            Self::UpToDate { current } => format!("Current (v{current})"),
            Self::Available { version, .. } => format!("Update to v{version}"),
            Self::Downloading { .. } => "Downloading…".into(),
            Self::ReadyToRestart { .. } => "Restart to apply".into(),
        }
    }
}

#[derive(Clone)]
pub struct HostUpdateCtx {
    pub peer: SocketAddr,
    pub psk: String,
    pub device_id: String,
}

enum Transfer {
    Host {
        url: String,
        id: String,
        key: [u8; 32],
        hash: [u8; 32],
        pin: [u8; 32],
    },
    GitHub {
        binary: ReleaseAsset,
        checksums: ReleaseAsset,
    },
}

struct Candidate {
    version: String,
    notes: Option<String>,
    transfer: Transfer,
}

impl Candidate {
    fn source(&self) -> ClientUpdateSource {
        match self.transfer {
            Transfer::Host { .. } => ClientUpdateSource::HostOta,
            Transfer::GitHub { .. } => ClientUpdateSource::GitHub,
        }
    }
}

#[derive(Default)]
struct Update {
    state: ClientUpdateState,
    candidate: Option<Candidate>,
    auto_update: bool,
}

impl Update {
    /// Publishes a check result and hands an auto-approved download back to the worker.
    fn finish_check(&mut self, found: Result<Option<Candidate>>) -> Option<Candidate> {
        self.candidate = None;
        self.state = match found {
            Ok(Some(candidate)) => {
                let state = ClientUpdateState::Available {
                    version: candidate.version.clone(),
                    source: candidate.source(),
                    notes: candidate.notes.clone(),
                };
                self.candidate = Some(candidate);
                state
            }
            Ok(None) => ClientUpdateState::UpToDate {
                current: CLIENT_VERSION.into(),
            },
            Err(error) => ClientUpdateState::Error(format!("{error:#}")),
        };
        if self.auto_update {
            self.begin_download()
        } else {
            None
        }
    }

    fn begin_download(&mut self) -> Option<Candidate> {
        let candidate = self.candidate.take()?;
        self.state = ClientUpdateState::Downloading {
            version: candidate.version.clone(),
            source: candidate.source(),
        };
        Some(candidate)
    }

    fn finish_download(&mut self, candidate: Candidate, result: Result<()>) {
        self.state = match result {
            Ok(()) => {
                let source = candidate.source();
                ClientUpdateState::ReadyToRestart {
                    version: candidate.version,
                    source,
                }
            }
            Err(error) => ClientUpdateState::Error(format!("{error:#}")),
        };
    }
}

#[derive(Default)]
pub struct ClientUpdater(Arc<Mutex<Update>>);

impl ClientUpdater {
    pub fn state(&self) -> ClientUpdateState {
        self.0.lock().unwrap().state.clone()
    }

    pub fn check(&self, host_ctx: Option<HostUpdateCtx>, auto_update: bool) -> bool {
        self.check_for_protocol(host_ctx, auto_update, None)
    }

    pub fn check_for_protocol(
        &self,
        host_ctx: Option<HostUpdateCtx>,
        auto_update: bool,
        protocol: Option<u8>,
    ) -> bool {
        {
            let mut update = self.0.lock().unwrap();
            if matches!(
                update.state,
                ClientUpdateState::Checking
                    | ClientUpdateState::Downloading { .. }
                    | ClientUpdateState::ReadyToRestart { .. }
            ) {
                return false;
            }
            update.auto_update = auto_update;
            update.state = ClientUpdateState::Checking;
            update.candidate = None;
        }
        self.spawn(move |shared| {
            let found = discover_update(host_ctx.as_ref(), protocol);
            let candidate = shared.lock().unwrap().finish_check(found);
            if let Some(candidate) = candidate {
                install(&shared, candidate);
            }
        });
        true
    }

    pub fn set_auto_update(&self, enabled: bool) {
        let candidate = {
            let mut update = self.0.lock().unwrap();
            update.auto_update = enabled;
            if enabled {
                update.begin_download()
            } else {
                None
            }
        };
        if let Some(candidate) = candidate {
            self.spawn(move |shared| install(&shared, candidate));
        }
    }

    pub fn start_download(&self) {
        let candidate = self.0.lock().unwrap().begin_download();
        if let Some(candidate) = candidate {
            self.spawn(move |shared| install(&shared, candidate));
        }
    }

    fn spawn(&self, job: impl FnOnce(Arc<Mutex<Update>>) + Send + 'static) {
        let shared = Arc::clone(&self.0);
        if let Err(error) = std::thread::Builder::new()
            .name("client-updater".into())
            .spawn(move || job(shared))
        {
            self.0.lock().unwrap().state =
                ClientUpdateState::Error(format!("Could not start update worker: {error}"));
        }
    }
}

fn discover_update(
    host: Option<&HostUpdateCtx>,
    protocol: Option<u8>,
) -> Result<Option<Candidate>> {
    let current = SemVer::parse(CLIENT_VERSION)?;
    let target = UpdateTarget::current().context("Updates are unavailable for this platform")?;
    if let Some(host) = host {
        let reply = match protocol {
            Some(protocol) => crate::net::query_host_update_info_for_protocol(
                host.peer,
                &host.psk,
                CLIENT_VERSION,
                target.as_str(),
                protocol,
            ),
            None => crate::net::query_host_update_info(
                host.peer,
                &host.psk,
                CLIENT_VERSION,
                target.as_str(),
            ),
        };
        let lan = reply.and_then(|reply| lan_candidate(host, &reply, &current));
        match lan {
            Ok(Some(candidate)) => return Ok(Some(candidate)),
            Ok(None) => {}
            Err(error) => log::debug!("LAN update check failed: {error:#}"),
        }
    }
    release_candidate(fetch_latest_release(None)?, &current, target)
}

fn ota_needed(
    reply: &UpdateInfoReplyPayload,
    current: &SemVer,
    local_hash: impl FnOnce() -> Result<[u8; 32]>,
) -> Result<bool> {
    if !reply.ota_available {
        return Ok(false);
    }
    let version = SemVer::parse(&reply.host_version)?;
    Ok(reply.host_protocol != PROTOCOL_VERSION
        || version > *current
        || (version >= *current && local_hash()? != reply.ota_blake3))
}

fn lan_candidate(
    host: &HostUpdateCtx,
    reply: &UpdateInfoReplyPayload,
    current: &SemVer,
) -> Result<Option<Candidate>> {
    if !ota_needed(reply, current, || blake3_file(executable_path()?))? {
        return Ok(None);
    }
    ensure!(
        reply.ota_port != 0 && reply.ota_size != 0,
        "Host advertised incomplete OTA metadata"
    );
    // devices.json generates 32 random bytes and sends their 64 hex digits in the pairing
    // bundle. hosts.json stores that same string. Use the decoded bytes for HTTPS auth,
    // and the original string as the PSK for UDP. Shared legacy PSKs have no device ID.
    let key: [u8; 32] = hex_decode(&host.psk)?
        .try_into()
        .ok()
        .context("Invalid paired-device key length")?;
    let mut endpoint = host.peer;
    endpoint.set_port(reply.ota_port);
    // The shared pinned HTTPS downloader accepts literal addresses without zone identifiers.
    if let SocketAddr::V6(v6) = endpoint {
        ensure!(
            v6.scope_id() == 0 || !v6.ip().is_unicast_link_local(),
            "LAN OTA cannot use a scoped link-local endpoint"
        );
    }
    let address = SocketAddr::new(endpoint.ip().to_canonical(), endpoint.port());
    Ok(Some(Candidate {
        version: SemVer::parse(&reply.host_version)?.to_string(),
        notes: None,
        transfer: Transfer::Host {
            url: format!("https://{address}/api/update/client"),
            id: host.device_id.clone(),
            key,
            hash: reply.ota_blake3,
            pin: reply.ota_cert_sha256,
        },
    }))
}

fn release_candidate(
    mut release: ReleaseInfo,
    current: &SemVer,
    target: UpdateTarget,
) -> Result<Option<Candidate>> {
    if !release.version.is_newer_than(current) {
        return Ok(None);
    }
    release
        .assets
        .retain(|asset| !asset.name.ends_with(".tar.gz"));
    let Some(binary) = select_asset_for(&release, UpdateComponent::Client, target) else {
        return Ok(None);
    };
    let checksums = select_checksum_asset(&release, &["SHA256SUMS", "BLAKE3SUMS"])
        .context("The release has no client checksum file")?;
    let transfer = Transfer::GitHub {
        binary: binary.clone(),
        checksums: checksums.clone(),
    };
    Ok(Some(Candidate {
        version: release.version.to_string(),
        notes: release.body,
        transfer,
    }))
}

fn install(shared: &Mutex<Update>, candidate: Candidate) {
    let result = install_candidate(&candidate);
    shared.lock().unwrap().finish_download(candidate, result);
}

fn unique_stage_path(exe: &Path) -> Result<PathBuf> {
    let mut stage_name = exe
        .file_name()
        .context("Missing executable filename")?
        .to_os_string();
    stage_name.push(format!(
        ".update.{}.{:016x}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    Ok(exe.with_file_name(stage_name))
}

fn install_candidate(candidate: &Candidate) -> Result<()> {
    install_candidate_with(executable_path()?, |staged| download(candidate, staged))
}

fn install_candidate_with(
    exe: &Path,
    download_fn: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let staged = unique_stage_path(exe)?;
    let result = download_fn(&staged).and_then(|()| apply_binary_update(exe, &staged));
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

fn download(candidate: &Candidate, staged: &Path) -> Result<()> {
    match &candidate.transfer {
        Transfer::Host {
            url,
            id,
            key,
            hash,
            pin,
        } => {
            let auth = make_device_auth_header(id, key, crate::hosts::now_unix());
            download_verified_binary(
                url,
                staged,
                ExpectedHash::Blake3(*hash),
                &[("Authorization", &auth)],
                Some(*pin),
            )
        }
        Transfer::GitHub { binary, checksums } => {
            let sums = fetch_text_url(
                &checksums.browser_download_url,
                1024 * 1024,
                &[],
                false,
                None,
            )?;
            let (hash, _) = parse_checksums_file(&sums)
                .into_iter()
                .find(|(_, name)| name == &binary.name)
                .context("The release checksum file has no entry for this client")?;
            let expected = if checksums.name.eq_ignore_ascii_case("BLAKE3SUMS") {
                ExpectedHash::from_hex_blake3(&hash)?
            } else {
                ExpectedHash::from_hex_sha256(&hash)?
            };
            download_verified_binary(&binary.browser_download_url, staged, expected, &[], None)
        }
    }
}

pub fn reexec_self() -> Result<()> {
    let mut args = std::env::args_os();
    let original_argv0 = args.next();
    let mut command = std::process::Command::new(executable_path()?);
    command.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if let Some(argv0) = original_argv0 {
            command.arg0(argv0);
        }
        Err(command.exec()).context("Restarting StreamDeck")
    }
    #[cfg(not(unix))]
    {
        let _ = original_argv0;
        command.spawn().context("Restarting StreamDeck")?;
        std::process::exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply() -> UpdateInfoReplyPayload {
        UpdateInfoReplyPayload {
            host_version: "1.0.0".into(),
            host_protocol: PROTOCOL_VERSION,
            latest_version: None,
            ota_available: true,
            ota_port: 8443,
            ota_size: 99,
            ota_blake3: [1; 32],
            ota_cert_sha256: [2; 32],
            nonce: [0; 16],
            auth_tag: [0; 16],
        }
    }

    fn host() -> HostUpdateCtx {
        HostUpdateCtx {
            peer: "127.0.0.1:47998".parse().unwrap(),
            device_id: "test-device".into(),
            psk: "ab".repeat(32),
        }
    }

    fn candidate() -> Candidate {
        lan_candidate(&host(), &reply(), &SemVer::parse("0.9.0").unwrap())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn manual_and_automatic_update_transitions() {
        for auto in [false, true] {
            let mut update = Update {
                state: ClientUpdateState::Checking,
                auto_update: auto,
                ..Update::default()
            };
            let found = update.finish_check(Ok(Some(candidate())));
            let installing = if auto {
                found.unwrap()
            } else {
                assert!(found.is_none());
                assert!(matches!(
                    update.state,
                    ClientUpdateState::Available {
                        source: ClientUpdateSource::HostOta,
                        ..
                    }
                ));
                update.begin_download().unwrap()
            };
            assert!(matches!(
                update.state,
                ClientUpdateState::Downloading { .. }
            ));
            assert!(update.begin_download().is_none());
            update.finish_download(installing, Ok(()));
            assert!(matches!(
                update.state,
                ClientUpdateState::ReadyToRestart { .. }
            ));
        }
    }

    #[test]
    fn transfer_hash_failure_is_an_error() {
        let mut update = Update {
            auto_update: true,
            ..Update::default()
        };
        let candidate = update.finish_check(Ok(Some(candidate()))).unwrap();
        update.finish_download(
            candidate,
            Err(anyhow::anyhow!("downloaded binary hash mismatch")),
        );
        assert_eq!(
            update.state,
            ClientUpdateState::Error("downloaded binary hash mismatch".into())
        );
    }

    #[test]
    fn detects_ota_by_version_hash_or_protocol() {
        let current = SemVer::parse("1.0.0").unwrap();
        let mut reply = reply();
        assert!(!ota_needed(&reply, &current, || Ok([1; 32])).unwrap());
        assert!(ota_needed(&reply, &current, || Ok([0; 32])).unwrap());
        reply.host_version = "v1.0.1".into();
        assert!(ota_needed(&reply, &current, || panic!("newer version needs no hash")).unwrap());
        reply.host_version = "1.0.0-rc.1".into();
        assert!(!ota_needed(&reply, &current, || panic!("older version needs no hash")).unwrap());
        reply.host_protocol = PROTOCOL_VERSION.wrapping_add(1);
        assert!(
            ota_needed(&reply, &current, || panic!(
                "protocol mismatch needs no hash"
            ))
            .unwrap()
        );
        reply.ota_available = false;
        assert!(!ota_needed(&reply, &current, || panic!("OTA unavailable")).unwrap());
    }

    #[test]
    fn release_requires_a_new_version_and_a_native_binary() {
        let mut release = ReleaseInfo {
            tag_name: "v1.2.0".into(),
            version: SemVer::parse("1.2.0").unwrap(),
            name: None,
            body: None,
            html_url: None,
            assets: Vec::new(),
        };
        let target = UpdateTarget::LinuxX86_64;
        let old = SemVer::parse("1.2.0-rc.2").unwrap();
        assert!(
            release_candidate(release.clone(), &old, target)
                .unwrap()
                .is_none()
        );
        for name in ["streamdeck-client-linux-x86_64", "SHA256SUMS"] {
            release.assets.push(ReleaseAsset {
                name: name.into(),
                browser_download_url: String::new(),
                size: 1,
            });
        }
        assert!(
            release_candidate(release.clone(), &old, target)
                .unwrap()
                .is_some()
        );
        assert!(
            release_candidate(release.clone(), &release.version, target)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn paired_hex_key_interoperates_with_device_auth() {
        let Transfer::Host { key, id, .. } = candidate().transfer else {
            panic!("expected LAN")
        };
        let header = make_device_auth_header(&id, &key, 1000);
        let verified =
            streamdeck_proto::updater::verify_device_auth_header(&header, 1000, |name| {
                (name == id).then_some([0xab; 32])
            });
        assert_eq!(verified.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn retry_succeeds_with_abandoned_stage_files_and_startup_cleanup_removes_them() {
        #[cfg(unix)]
        const OLD_EXE: &[u8] = b"\x7fELF old client";
        #[cfg(unix)]
        const NEW_EXE: &[u8] = b"\x7fELF new client";
        #[cfg(windows)]
        const OLD_EXE: &[u8] = b"MZ\x00\x00 old client";
        #[cfg(windows)]
        const NEW_EXE: &[u8] = b"MZ\x00\x00 new client";

        let dir = std::env::temp_dir().join(format!(
            "streamdeck-client-updater-retry-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("streamdeck-client");
        let abandoned_legacy = dir.join("streamdeck-client.update.tmp");
        let abandoned_unique = dir.join("streamdeck-client.update.99999.0000000000000001.tmp");
        std::fs::write(&exe, OLD_EXE).unwrap();
        std::fs::write(&abandoned_legacy, b"abandoned legacy").unwrap();
        std::fs::write(&abandoned_unique, b"abandoned unique").unwrap();

        // First attempt creates a unique stage file, fails, and removes only its own stage file.
        let mut failed_stage = None;
        assert!(
            install_candidate_with(&exe, |staged| {
                use std::io::Write;
                let mut f = std::fs::File::options()
                    .write(true)
                    .create_new(true)
                    .open(staged)?;
                f.write_all(b"partial")?;
                failed_stage = Some(staged.to_path_buf());
                anyhow::bail!("simulated download failure")
            })
            .is_err()
        );
        let failed_stage = failed_stage.unwrap();
        assert_ne!(failed_stage, abandoned_legacy);
        assert_ne!(failed_stage, abandoned_unique);
        assert!(!failed_stage.exists());
        assert_eq!(std::fs::read(&exe).unwrap(), OLD_EXE);

        // Retry succeeds with `create_new` despite abandoned legacy and unique stage files still present.
        install_candidate_with(&exe, |staged| {
            use std::io::Write;
            let mut f = std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(staged)?;
            f.write_all(NEW_EXE)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), NEW_EXE);

        // Startup cleanup removes both legacy and unique abandoned stage files (plus backup).
        cleanup_stale_update_files(&exe);
        assert!(!abandoned_legacy.exists());
        assert!(!abandoned_unique.exists());
        assert!(!dir.join("streamdeck-client.prev").exists());
        assert!(!dir.join("streamdeck-client.old").exists());
        assert_eq!(std::fs::read(&exe).unwrap(), NEW_EXE);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
