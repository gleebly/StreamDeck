//! The PCs this device has paired with, in `~/.config/streamdeck/hosts.json` (mode 0600, replaced atomically).
//!
//! Each entry holds the device's own key for that PC (what the host's `PairResult` sealed), so the file is a secret:
//! it is written only by owner, its key is never logged, and a file that does not parse is left alone (and kept as
//! `hosts.json.corrupt` on the next save) rather than silently emptied.

use crate::launcher::{KeptChoice, StreamProfile};
use anyhow::{Context, Result, bail};
use streamdeck_proto::packet::VideoCodec;
use streamdeck_proto::pairing::PairBundle;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

const FILE_VERSION: u32 = 1;
/// Most PCs remembered; a device pairs with a handful at most.
pub const MAX_HOSTS: usize = 32;
/// Most endpoints kept per PC: LAN, IPv6, Tailscale and a few the PC advertised.
pub const MAX_ENDPOINTS: usize = 12;
/// Longest id, key or name accepted from the file (the pairing bundle allows 128 bytes).
const MAX_FIELD: usize = 128;

/// One paired PC.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHost {
    pub host_id: String,
    pub host_name: String,
    pub device_id: String,
    /// This device's key on that PC: the "PSK" of every authenticated packet. Never logged.
    pub device_key: String,
    /// `ip:port` strings, the most useful first.
    pub endpoints: Vec<String>,
    /// Unix seconds; 0 if never connected.
    #[serde(default)]
    pub last_connected_at: u64,
    #[serde(default)]
    pub preferred_width: Option<u16>,
    #[serde(default)]
    pub preferred_height: Option<u16>,
    #[serde(default)]
    pub preferred_fps: Option<u16>,
    #[serde(default)]
    pub preferred_codec: Option<String>,
    /// The preferred size and rate were picked in the settings drawer. Without this they are what older builds saved
    /// on every launch, a stray press of Y included, and are ignored.
    #[serde(default)]
    pub quality_chosen: bool,
    /// The same for the preferred codec.
    #[serde(default)]
    pub codec_chosen: bool,
}

impl std::fmt::Debug for SavedHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedHost")
            .field("host_id", &self.host_id)
            .field("host_name", &self.host_name)
            .field("device_id", &self.device_id)
            .field("device_key", &"<redacted>")
            .field("endpoints", &self.endpoints)
            .field("last_connected_at", &self.last_connected_at)
            .field("preferred_width", &self.preferred_width)
            .field("preferred_height", &self.preferred_height)
            .field("preferred_fps", &self.preferred_fps)
            .field("preferred_codec", &self.preferred_codec)
            .field("quality_chosen", &self.quality_chosen)
            .field("codec_chosen", &self.codec_chosen)
            .finish()
    }
}

/// Whether `ep` is worth trying: not unspecified, multicast, broadcast, or port 0.
fn usable_endpoint(ep: SocketAddr) -> bool {
    let ip = ep.ip().to_canonical();
    let broadcast = matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
    ep.port() != 0 && !ip.is_unspecified() && !ip.is_multicast() && !broadcast
}

/// `ep` in its canonical form (an IPv4-mapped IPv6 address as plain IPv4), so the same PC is not listed twice.
fn canonical(ep: SocketAddr) -> SocketAddr {
    SocketAddr::new(ep.ip().to_canonical(), ep.port())
}

impl SavedHost {
    /// The endpoints that parse and are usable, in order.
    pub fn endpoint_addrs(&self) -> Vec<SocketAddr> {
        self.endpoints.iter().filter_map(|e| e.parse::<SocketAddr>().ok()).filter(|e| usable_endpoint(*e)).collect()
    }

    /// The stream profile remembered for this PC, on top of `base`.
    pub fn apply_profile(&self, base: StreamProfile) -> StreamProfile {
        let codec = self
            .preferred_codec
            .as_deref()
            .filter(|_| self.codec_chosen)
            .and_then(|name| [VideoCodec::Hevc10, VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264].into_iter().find(|c| c.name() == name))
            .unwrap_or(base.codec);
        let chosen = self.quality_chosen;
        StreamProfile {
            width: self.preferred_width.filter(|w| chosen && (320..=7680).contains(w)).unwrap_or(base.width),
            height: self.preferred_height.filter(|h| chosen && (240..=4320).contains(h)).unwrap_or(base.height),
            fps: self.preferred_fps.filter(|f| chosen && (24..=240).contains(f)).unwrap_or(base.fps),
            codec,
            max_bitrate_kbps: base.max_bitrate_kbps,
        }
    }

    /// Adds the usable endpoints of `eps` that are new, keeping at most `MAX_ENDPOINTS`. Whether anything changed.
    fn add_endpoints(&mut self, eps: impl IntoIterator<Item = SocketAddr>) -> bool {
        let mut changed = false;
        for ep in eps.into_iter().map(canonical).filter(|e| usable_endpoint(*e)) {
            let text = ep.to_string();
            if self.endpoints.len() < MAX_ENDPOINTS && !self.endpoints.contains(&text) {
                self.endpoints.push(text);
                changed = true;
            }
        }
        changed
    }

    /// Merges freshly discovered/advertised endpoints. Unlike `add_endpoints`, when the list is already at
    /// `MAX_ENDPOINTS` it evicts an older stale entry (preferring the most-crowded path class, such as rotated
    /// IPv6 addresses) to make room for a newly discovered endpoint.
    fn merge_live_endpoints(&mut self, eps: impl IntoIterator<Item = SocketAddr>) -> bool {
        let mut incoming: Vec<String> = Vec::new();
        for ep in eps.into_iter().map(canonical).filter(|e| usable_endpoint(*e)) {
            let text = ep.to_string();
            if !incoming.contains(&text) {
                incoming.push(text);
            }
        }
        let mut changed = false;
        for text in &incoming {
            if self.endpoints.contains(text) {
                continue;
            }
            if self.endpoints.len() >= MAX_ENDPOINTS {
                let Some(victim) = self.eviction_index(&incoming, text, crate::net::classify_path) else {
                    continue;
                };
                self.endpoints.remove(victim);
            }
            self.endpoints.push(text.clone());
            changed = true;
        }
        changed
    }

    /// Picks which existing endpoint to drop when the list is full, protecting sole entries of other path
    /// classes and keeping ZeroTier endpoints when direct addresses rotate.
    fn eviction_index(
        &self,
        keep: &[String],
        incoming: &str,
        classify_path: impl Fn(SocketAddr) -> &'static str,
    ) -> Option<usize> {
        const ZEROTIER: usize = 2;
        const OTHER: usize = 3;
        let bucket = |s: &str| -> usize {
            match s.parse::<SocketAddr>().ok().map(&classify_path) {
                Some("LAN" | "LAN-V6") => 0,
                Some("TAILSCALE") => 1,
                Some("ZEROTIER") => ZEROTIER,
                _ => OTHER,
            }
        };
        let buckets: Vec<_> = self.endpoints.iter().map(|ep| bucket(ep)).collect();
        let mut counts = [0usize; 4];
        for &b in &buckets {
            counts[b] += 1;
        }
        let incoming_bucket = bucket(incoming);
        let candidates = || self.endpoints.iter().zip(&buckets).enumerate()
            .filter(|&(_, (_, &b))| incoming_bucket != OTHER || b != ZEROTIER);
        // 1. Prefer a non-incoming entry from any crowded class (count > 1) or from the incoming class itself.
        if let Some((idx, _)) = candidates()
            .filter(|&(_, (ep, &b))| !keep.contains(ep) && (counts[b] > 1 || b == incoming_bucket))
            .max_by_key(|&(idx, (_, &b))| {
                (counts[b], b == incoming_bucket, std::cmp::Reverse(idx))
            })
        {
            return Some(idx);
        }
        // 2. Otherwise evict the oldest entry from the most-crowded class (count > 1) without touching a
        //    sole entry of another class, or fall back to any non-incoming entry.
        candidates()
            .filter(|&(_, (ep, &b))| counts[b] > 1 || !keep.contains(ep))
            .max_by_key(|&(idx, (_, &b))| {
                (counts[b] > 1, counts[b], b == incoming_bucket, std::cmp::Reverse(idx))
            })
            .map(|(idx, _)| idx)
    }

    /// Why this entry cannot be used, if it cannot.
    fn invalid_reason(&self) -> Option<&'static str> {
        let bad = |s: &str| s.is_empty() || s.len() > MAX_FIELD || s.chars().any(char::is_control);
        if bad(&self.host_id) {
            Some("host id")
        } else if bad(&self.device_id) {
            Some("device id")
        } else if bad(&self.device_key) {
            Some("device key")
        } else if self.host_name.len() > MAX_FIELD {
            Some("host name")
        } else {
            None
        }
    }
}

#[derive(Serialize, Deserialize)]
struct HostsFile {
    version: u32,
    hosts: Vec<SavedHost>,
}

/// The paired PCs, and where they are kept.
#[derive(Debug)]
pub struct HostStore {
    /// `None`: kept in memory only (no config directory, or the file could not be read).
    path: Option<PathBuf>,
    hosts: Vec<SavedHost>,
    /// The file on disk did not parse: it is moved to `.corrupt` before anything is written over it.
    corrupt: bool,
}

/// Unix seconds now.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl HostStore {
    /// A store that is never written.
    pub fn in_memory() -> Self {
        Self { path: None, hosts: Vec::new(), corrupt: false }
    }

    /// `hosts.json` in the config directory. Without a config directory the store lives in memory.
    pub fn load() -> Result<Self> {
        match crate::settings::config_dir() {
            Some(dir) => Self::load_from(&dir.join("hosts.json")),
            None => Ok(Self::in_memory()),
        }
    }

    /// The store kept at `path`. A missing file is an empty store; a file that cannot be read is an error (nothing
    /// is written over it); a file that does not parse gives an empty store that moves it to `.corrupt` before its
    /// first save. Entries that are unusable or repeat a host are dropped with a warning.
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // On Windows, opening a file beneath a non-directory path returns
                // ERROR_PATH_NOT_FOUND (mapped to ErrorKind::NotFound) instead of NotADirectory.
                if let Some(parent) = path.parent()
                    && parent.metadata().is_ok_and(|m| !m.is_dir())
                {
                    return Err(e).with_context(|| format!("reading paired PCs from {}", path.display()));
                }
                return Ok(Self { path: Some(path.to_path_buf()), hosts: Vec::new(), corrupt: false });
            }
            Err(e) => return Err(e).with_context(|| format!("reading paired PCs from {}", path.display())),
        };
        let parsed = match serde_json::from_str::<HostsFile>(&text) {
            Ok(file) if file.version == FILE_VERSION => file,
            Ok(file) => {
                log::warn!("{} is version {}, expected {FILE_VERSION}; leaving it untouched", path.display(), file.version);
                return Ok(Self { path: Some(path.to_path_buf()), hosts: Vec::new(), corrupt: true });
            }
            Err(e) => {
                // The serde error names a line and column, never the file's contents.
                log::warn!("{} does not parse ({e}); it is kept as hosts.json.corrupt on the next save", path.display());
                return Ok(Self { path: Some(path.to_path_buf()), hosts: Vec::new(), corrupt: true });
            }
        };
        let mut hosts: Vec<SavedHost> = Vec::new();
        for mut host in parsed.hosts {
            if let Some(why) = host.invalid_reason() {
                log::warn!("Skipping a paired PC in {} with an unusable {why}", path.display());
                continue;
            }
            if hosts.iter().any(|h| h.host_id == host.host_id) || hosts.len() >= MAX_HOSTS {
                continue;
            }
            let eps = host.endpoint_addrs();
            host.endpoints.clear();
            host.add_endpoints(eps);
            hosts.push(host);
        }
        Ok(Self { path: Some(path.to_path_buf()), hosts, corrupt: false })
    }

    /// Every paired PC, the most recently used first.
    pub fn list(&self) -> Vec<SavedHost> {
        let mut out = self.hosts.clone();
        out.sort_by(|a, b| b.last_connected_at.cmp(&a.last_connected_at).then_with(|| a.host_name.cmp(&b.host_name)));
        out
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    pub fn get(&self, host_id: &str) -> Option<&SavedHost> {
        self.hosts.iter().find(|h| h.host_id == host_id)
    }

    pub fn most_recent(&self) -> Option<SavedHost> {
        self.list().into_iter().next()
    }

    /// Applies `change` and saves; if saving fails the store is as it was and the error is returned.
    fn mutate<T>(&mut self, change: impl FnOnce(&mut Vec<SavedHost>) -> T) -> Result<T> {
        let before = self.hosts.clone();
        let out = change(&mut self.hosts);
        if self.hosts != before
            && let Err(e) = self.save()
        {
            self.hosts = before;
            return Err(e);
        }
        Ok(out)
    }

    /// Remembers the PC a pairing just added this device to (replacing the key of an earlier pairing with it) and
    /// returns it. `responder` is the address that answered the pairing; it is tried first.
    pub fn upsert_from_bundle(&mut self, bundle: &PairBundle, responder: SocketAddr, now_unix: u64) -> Result<SavedHost> {
        let fresh = Self::host_from_bundle(bundle, responder, now_unix);
        if let Some(why) = fresh.invalid_reason() {
            bail!("the PC sent a pairing with an unusable {why}");
        }
        self.mutate(|hosts| {
            match hosts.iter_mut().find(|h| h.host_id == fresh.host_id) {
                Some(existing) => {
                    // Fresh credentials and endpoints; the stream preferences stay.
                    let old_eps = existing.endpoint_addrs();
                    existing.host_name = fresh.host_name.clone();
                    existing.device_id = fresh.device_id.clone();
                    existing.device_key = fresh.device_key.clone();
                    existing.endpoints = fresh.endpoints.clone();
                    existing.add_endpoints(old_eps);
                    existing.last_connected_at = now_unix;
                    existing.clone()
                }
                None => {
                    if hosts.len() >= MAX_HOSTS {
                        // Forget the PC used longest ago.
                        if let Some(oldest) =
                            hosts.iter().enumerate().min_by_key(|(_, h)| h.last_connected_at).map(|(i, _)| i)
                        {
                            hosts.remove(oldest);
                        }
                    }
                    hosts.push(fresh.clone());
                    fresh.clone()
                }
            }
        })
    }

    /// The `SavedHost` a pairing bundle describes, without storing it.
    pub fn host_from_bundle(bundle: &PairBundle, responder: SocketAddr, now_unix: u64) -> SavedHost {
        let mut host = SavedHost {
            host_id: bundle.host_id.clone(),
            host_name: bundle.host_name.clone(),
            device_id: bundle.device_id.clone(),
            device_key: bundle.device_key.clone(),
            endpoints: Vec::new(),
            last_connected_at: now_unix,
            preferred_width: None,
            preferred_height: None,
            preferred_fps: None,
            preferred_codec: None,
            quality_chosen: false,
            codec_chosen: false,
        };
        host.add_endpoints(std::iter::once(responder).chain(bundle.endpoints.iter().copied()));
        host
    }

    /// Adds endpoints found for `host_id` (by discovery, or a `Pong`). Whether anything changed.
    pub fn merge_endpoints(&mut self, host_id: &str, discovered: &[SocketAddr]) -> Result<bool> {
        self.mutate(|hosts| {
            hosts
                .iter_mut()
                .find(|h| h.host_id == host_id)
                .is_some_and(|h| h.merge_live_endpoints(discovered.iter().copied()))
        })
    }

    /// Notes that `host_id` was just connected to.
    pub fn touch_connected(&mut self, host_id: &str, now_unix: u64) -> Result<()> {
        self.mutate(|hosts| {
            if let Some(h) = hosts.iter_mut().find(|h| h.host_id == host_id) {
                h.last_connected_at = now_unix;
            }
        })
    }

    /// Forgets `host_id`. Whether it was there.
    pub fn remove(&mut self, host_id: &str) -> Result<bool> {
        self.mutate(|hosts| {
            let before = hosts.len();
            hosts.retain(|h| h.host_id != host_id);
            hosts.len() != before
        })
    }

    /// Remembers what was picked in the settings drawer for `host_id`; the rest stays as it was. Whether anything
    /// changed.
    pub fn keep_choice(&mut self, host_id: &str, choice: &KeptChoice) -> Result<bool> {
        self.mutate(|hosts| {
            let Some(h) = hosts.iter_mut().find(|h| h.host_id == host_id) else { return false };
            let before = h.clone();
            if let Some((width, height, fps)) = choice.quality {
                (h.preferred_width, h.preferred_height, h.preferred_fps) = (Some(width), Some(height), Some(fps));
                h.quality_chosen = true;
            }
            if let Some(codec) = choice.codec {
                h.preferred_codec = Some(codec.name().to_string());
                h.codec_chosen = true;
            }
            *h != before
        })
    }

    /// Writes the store: a temporary file made only for its owner, flushed to disk, then renamed over the old one.
    fn save(&mut self) -> Result<()> {
        let Some(path) = self.path.clone() else { return Ok(()) };
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        if self.corrupt && path.exists() {
            let backup = path.with_extension("json.corrupt");
            std::fs::rename(&path, &backup)
                .with_context(|| format!("keeping the unreadable {} as {}", path.display(), backup.display()))?;
            log::warn!("Kept the unreadable paired-PC list as {}", backup.display());
        }
        self.corrupt = false;
        let text = serde_json::to_string_pretty(&HostsFile { version: FILE_VERSION, hosts: self.hosts.clone() })
            .context("encoding paired PCs")?;
        let tmp = path.with_extension("json.tmp");
        let written = write_private(&tmp, text.as_bytes()).and_then(|()| {
            std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))
        });
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written?;
        if let Some(dir) = path.parent()
            && let Ok(d) = std::fs::File::open(dir)
        {
            // Makes the rename itself durable; failing this loses nothing that is not already on disk.
            let _ = d.sync_all();
        }
        Ok(())
    }
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
    }
}

/// Writes `bytes` to a new `path` readable and writable by the owner only, and flushes it to disk.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    {
        // The umask can only take bits away from 0600, but say it outright.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting {}", path.display()))?;
    }
    file.write_all(bytes).with_context(|| format!("writing {}", path.display()))?;
    file.sync_all().with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh directory of its own under the system temp dir, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "streamdeck-hosts-{name}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("streamdeck").join("hosts.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn bundle(host_id: &str, key: &str) -> PairBundle {
        PairBundle {
            device_id: "dev-1".into(),
            device_key: key.into(),
            host_id: host_id.into(),
            host_name: "Den PC".into(),
            endpoints: vec!["192.168.5.13:47998".parse().unwrap(), "[2403:581b::1]:47998".parse().unwrap()],
        }
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_pairing_is_saved_privately_and_atomically_and_loads_back() {
        let dir = TempDir::new("save");
        let path = dir.file();
        let mut store = HostStore::load_from(&path).unwrap();
        assert!(store.is_empty(), "a missing file is an empty store");
        let host = store.upsert_from_bundle(&bundle("a1", "secret-key-1"), addr("[::ffff:192.168.5.13]:47998"), 100).unwrap();
        // The responder comes first, mapped addresses are canonical, nothing repeats.
        assert_eq!(host.endpoints, ["192.168.5.13:47998", "[2403:581b::1]:47998"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert!(!path.with_extension("json.tmp").exists(), "no temporary file left behind");
        let back = HostStore::load_from(&path).unwrap();
        assert_eq!(back.list(), vec![host]);
        assert_eq!(back.get("a1").unwrap().device_key, "secret-key-1");
    }

    #[test]
    fn a_corrupt_file_fails_closed_and_is_kept_aside_on_the_next_save() {
        let dir = TempDir::new("corrupt");
        let path = dir.file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ this is not json").unwrap();
        let mut store = HostStore::load_from(&path).unwrap();
        assert!(store.is_empty());
        // Loading changed nothing on disk.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ this is not json");
        store.upsert_from_bundle(&bundle("a1", "k"), addr("10.0.0.2:47998"), 5).unwrap();
        assert_eq!(std::fs::read_to_string(path.with_extension("json.corrupt")).unwrap(), "{ this is not json");
        assert_eq!(HostStore::load_from(&path).unwrap().list().len(), 1);
        // A file of a newer version is treated the same way.
        std::fs::write(&path, r#"{"version":99,"hosts":[]}"#).unwrap();
        assert!(HostStore::load_from(&path).unwrap().corrupt);
    }

    #[test]
    fn unusable_or_repeated_entries_are_dropped_on_load() {
        let dir = TempDir::new("junk");
        let path = dir.file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let entry = |id: &str, key: &str, eps: &str| {
            format!(
                r#"{{"host_id":"{id}","host_name":"PC","device_id":"d","device_key":"{key}","endpoints":[{eps}]}}"#
            )
        };
        let text = format!(
            r#"{{"version":1,"hosts":[{},{},{}]}}"#,
            entry("a", "k", r#""10.0.0.2:47998","nonsense","0.0.0.0:47998","224.0.0.1:47998","10.0.0.2:0""#),
            entry("a", "other", ""),
            entry("b", "", "")
        );
        std::fs::write(&path, text).unwrap();
        let store = HostStore::load_from(&path).unwrap();
        let hosts = store.list();
        assert_eq!(hosts.len(), 1);
        assert_eq!((hosts[0].device_key.as_str(), hosts[0].endpoints.as_slice()), ("k", &["10.0.0.2:47998".to_string()][..]));
    }

    #[test]
    fn re_pairing_replaces_the_key_and_keeps_preferences() {
        let dir = TempDir::new("repair");
        let mut store = HostStore::load_from(&dir.file()).unwrap();
        store.upsert_from_bundle(&bundle("a1", "old"), addr("10.0.0.2:47998"), 10).unwrap();
        let profile = StreamProfile { width: 1280, height: 800, fps: 60, codec: VideoCodec::Hevc, max_bitrate_kbps: 40_000 };
        let choice = KeptChoice { quality: Some((1280, 800, 60)), codec: Some(VideoCodec::Hevc) };
        assert!(store.keep_choice("a1", &choice).unwrap());
        assert!(!store.keep_choice("a1", &choice).unwrap(), "unchanged");
        assert!(!store.keep_choice("a1", &KeptChoice::default()).unwrap(), "nothing picked, nothing saved");
        assert!(!store.keep_choice("nope", &choice).unwrap());
        let again = store.upsert_from_bundle(&bundle("a1", "new"), addr("10.0.0.9:47998"), 20).unwrap();
        assert_eq!(again.device_key, "new");
        assert_eq!((again.preferred_width, again.preferred_fps, again.preferred_codec.as_deref()), (Some(1280), Some(60), Some("HEVC")));
        assert_eq!(again.endpoints[0], "10.0.0.9:47998");
        assert!(again.endpoints.contains(&"10.0.0.2:47998".to_string()), "old endpoints kept after the new ones");
        assert_eq!(store.list().len(), 1);
        let base = StreamProfile { width: 1920, height: 1080, fps: 90, codec: VideoCodec::Hevc10, max_bitrate_kbps: 65_000 };
        assert_eq!(again.apply_profile(base), StreamProfile { max_bitrate_kbps: 65_000, ..profile });
        // It survives a restart too.
        let reloaded = HostStore::load_from(&dir.file()).unwrap();
        assert_eq!(reloaded.get("a1").unwrap().apply_profile(base), StreamProfile { max_bitrate_kbps: 65_000, ..profile });
    }

    #[test]
    fn a_quality_saved_without_being_chosen_does_not_override_the_default() {
        // What builds up to 4e3f602 wrote on every launch: two presses of Y pinned the PC to 800p60 for good.
        let dir = TempDir::new("pinned");
        let path = dir.file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"version":1,"hosts":[{"host_id":"a1","host_name":"PC","device_id":"d","device_key":"k",
                "endpoints":["10.0.0.2:47998"],"last_connected_at":5,"preferred_width":1280,"preferred_height":800,
                "preferred_fps":60,"preferred_codec":"HEVC"}]}"#,
        )
        .unwrap();
        let base = StreamProfile { width: 1920, height: 1080, fps: 90, codec: VideoCodec::Hevc10, max_bitrate_kbps: 65_000 };
        let host = HostStore::load_from(&path).unwrap().most_recent().expect("the pairing is kept");
        assert_eq!(host.apply_profile(base), base);
    }

    #[test]
    fn endpoints_merge_without_repeats_or_junk_and_stay_bounded() {
        let dir = TempDir::new("merge");
        let mut store = HostStore::load_from(&dir.file()).unwrap();
        store.upsert_from_bundle(&bundle("a1", "k"), addr("192.168.5.13:47998"), 10).unwrap();
        assert!(!store.merge_endpoints("a1", &[addr("192.168.5.13:47998"), addr("[::ffff:192.168.5.13]:47998")]).unwrap());
        assert!(store.merge_endpoints("a1", &[addr("100.64.1.2:47998"), addr("255.255.255.255:47998")]).unwrap());
        assert!(!store.merge_endpoints("unknown", &[addr("100.64.1.3:47998")]).unwrap());
        let eps = store.get("a1").unwrap().endpoints.clone();
        assert_eq!(eps.last().unwrap(), "100.64.1.2:47998");
        assert!(!eps.iter().any(|e| e.starts_with("255.")));
        let many: Vec<SocketAddr> = (1..=40).map(|i| SocketAddr::from(([10, 1, 0, i], 47998))).collect();
        store.merge_endpoints("a1", &many).unwrap();
        assert_eq!(store.get("a1").unwrap().endpoints.len(), MAX_ENDPOINTS);
        // Saved: a reload sees the same.
        assert_eq!(HostStore::load_from(&dir.file()).unwrap().get("a1").unwrap().endpoints.len(), MAX_ENDPOINTS);
    }

    #[test]
    fn full_endpoint_list_evicts_crowded_stale_entries_for_tailscale() {
        let dir = TempDir::new("evict-ts");
        let mut store = HostStore::load_from(&dir.file()).unwrap();
        store.upsert_from_bundle(&bundle("a1", "k"), addr("192.168.5.13:47998"), 10).unwrap();
        // Fill remaining slots with rotated global IPv6 addresses.
        let rotated: Vec<SocketAddr> = (2..=15)
            .map(|i| format!("[2403:581b:8899::{i}]:47998").parse().unwrap())
            .collect();
        store.merge_endpoints("a1", &rotated).unwrap();
        assert_eq!(store.get("a1").unwrap().endpoints.len(), MAX_ENDPOINTS);
        // Now the host advertises its Tailscale IPv4 & IPv6 — both must be saved while keeping LAN intact.
        let ts_v4 = addr("100.84.178.10:47998");
        let ts_v6 = addr("[fd7a:115c:a1e0::4d30:b20b]:47998");
        assert!(store.merge_endpoints("a1", &[ts_v4, ts_v6]).unwrap());
        let eps = &store.get("a1").unwrap().endpoints;
        assert_eq!(eps.len(), MAX_ENDPOINTS);
        assert!(eps.contains(&"192.168.5.13:47998".to_string()), "LAN kept: {eps:?}");
        assert!(eps.contains(&"100.84.178.10:47998".to_string()), "Tailscale v4 saved: {eps:?}");
        assert!(eps.contains(&"[fd7a:115c:a1e0::4d30:b20b]:47998".to_string()), "Tailscale v6 saved: {eps:?}");
    }

    #[test]
    fn rotated_ipv6_cannot_evict_saved_zerotier_endpoints() {
        let mut host = HostStore::host_from_bundle(&bundle("a1", "k"), addr("10.147.20.5:47998"), 10);
        let rotated = "[2403:581b::2]:47998".to_string();
        let stale = "[2403:581b::1]:47998".to_string();
        host.endpoints = (1..MAX_ENDPOINTS).map(|i| format!("10.147.20.{i}:47998")).collect();
        host.endpoints.push(stale.clone());
        let classify = |addr| crate::net::classify_path_with_zerotier(addr, &[(0x0a93_1400, 0xffff_ff00)], &[]);
        let victim = host.eviction_index(std::slice::from_ref(&rotated), &rotated, classify).unwrap();
        assert_eq!(host.endpoints[victim], stale);
        host.endpoints[victim] = "10.147.20.250:47998".into();
        assert_eq!(host.eviction_index(std::slice::from_ref(&rotated), &rotated, classify), None);
    }

    #[test]
    fn hosts_list_newest_first_and_can_be_removed() {
        let dir = TempDir::new("order");
        let mut store = HostStore::load_from(&dir.file()).unwrap();
        store.upsert_from_bundle(&bundle("a", "k"), addr("10.0.0.2:47998"), 10).unwrap();
        store.upsert_from_bundle(&bundle("b", "k"), addr("10.0.0.3:47998"), 30).unwrap();
        store.upsert_from_bundle(&bundle("c", "k"), addr("10.0.0.4:47998"), 20).unwrap();
        let ids = |s: &HostStore| s.list().into_iter().map(|h| h.host_id).collect::<Vec<_>>();
        assert_eq!(ids(&store), ["b", "c", "a"]);
        store.touch_connected("a", 99).unwrap();
        assert_eq!(store.most_recent().unwrap().host_id, "a");
        assert!(store.remove("c").unwrap());
        assert!(!store.remove("c").unwrap());
        assert_eq!(ids(&HostStore::load_from(&dir.file()).unwrap()), ["a", "b"]);
    }

    #[test]
    fn a_failed_save_leaves_the_store_as_it_was() {
        let dir = TempDir::new("readonly");
        // The "directory" for hosts.json is a file, so nothing can be written there.
        let blocker = dir.0.join("blocked");
        std::fs::write(&blocker, "").unwrap();
        // Reading through it fails too, and a store that cannot be read is an error, not an empty list.
        assert!(HostStore::load_from(&blocker.join("hosts.json")).is_err());
        let mut store = HostStore { path: Some(blocker.join("hosts.json")), hosts: Vec::new(), corrupt: false };
        assert!(store.upsert_from_bundle(&bundle("a", "k"), addr("10.0.0.2:47998"), 1).is_err());
        assert!(store.is_empty(), "rolled back");
    }

    #[test]
    fn the_device_key_never_shows_in_debug_output() {
        let host = HostStore::host_from_bundle(&bundle("a1", "super-secret-device-key"), addr("10.0.0.2:47998"), 1);
        let text = format!("{host:?} {:?}", HostStore { path: None, hosts: vec![host.clone()], corrupt: false });
        assert!(!text.contains("super-secret-device-key"), "{text}");
        assert!(text.contains("<redacted>") && text.contains("Den PC"));
    }

    #[test]
    fn an_invalid_bundle_is_refused() {
        let mut store = HostStore::in_memory();
        assert!(store.upsert_from_bundle(&bundle("", "k"), addr("10.0.0.2:47998"), 1).is_err());
        assert!(store.upsert_from_bundle(&bundle("a\nb", "k"), addr("10.0.0.2:47998"), 1).is_err());
        assert!(store.upsert_from_bundle(&bundle("a", "k"), addr("10.0.0.2:47998"), 1).is_ok(), "in memory needs no file");
    }
}
