//! Native clients (Decks, desktop apps) paired with this host, each with a key of its own, and the host's own id.
//!
//! - `~/.config/streamdeck/host-id`: 32 lowercase hex characters (16 random bytes), made once and kept, so that a
//!   client can tell this host from another one with the same name.
//! - `~/.config/streamdeck/devices.json`: the paired devices, written whole (a temporary file renamed over it), mode
//!   0600. Each device's `key` is a 64-hex-character secret (256 random bits) that takes the place of the shared PSK in
//!   the handshake. It never leaves this module except to sign a reply to that device, and to hand it over once when
//!   the device is paired: logs and the control socket see `NativeDeviceInfo`, which has no key.
//!
//! JSON names (for the desktop app): `DeviceKind` is `"steam_deck"`, `"desktop"` or `"other"`; a device is
//! `{"id","name","kind","paired_at","last_seen_at","last_addr"}` with Unix seconds and `last_addr` null or `"ip:port"`.
//!
//! A `devices.json` that cannot be read or parsed leaves the store empty (no device can authenticate with a key from
//! it: fail closed) and the file untouched. The first change after that moves it to `devices.json.corrupt` before the
//! new list is written, so nothing is lost without a trace.
//!
//! Clients paired before this registry use the shared PSK (`~/.config/streamdeck/psk`) as before: `authenticate`
//! falls back to it, as "Legacy paired client".

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Paired native devices at most.
pub const MAX_NATIVE_DEVICES: usize = 32;
/// The name a client that authenticated with the shared PSK goes by.
pub const LEGACY_DEVICE_NAME: &str = "Legacy paired client";
/// A device's `last_seen_at` reaches the disk at most this often (seconds), so that packets do not write the file.
const LAST_SEEN_SAVE_EVERY: u64 = 60;
/// Longest device name, in characters.
pub const MAX_NAME_CHARS: usize = 48;

/// `$XDG_CONFIG_HOME/streamdeck` (else `$HOME/.config/streamdeck`); on Windows `%APPDATA%\streamdeck`. As the PSK.
pub fn config_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var("APPDATA").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".into());
        PathBuf::from(base).join("streamdeck")
    }
    #[cfg(not(target_os = "windows"))]
    {
        let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        non_empty("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| non_empty("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join(".config"))
            .join("streamdeck")
    }
}

/// Writes `path` whole or not at all: a private (0600) temporary file next to it, synced, then renamed over it.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    use std::fs::File;
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::{self, Write};
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn rename_replace(tmp: &Path, path: &Path) -> io::Result<()> {
        let renamed = std::fs::rename(tmp, path);
        #[cfg(target_os = "windows")]
        if let Err(e) = &renamed
            && matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
            )
            && path.is_file()
        {
            std::fs::remove_file(path)?;
            return std::fs::rename(tmp, path);
        }
        renamed
    }

    let write = || -> io::Result<()> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut dirs = DirBuilder::new();
        dirs.recursive(true);
        #[cfg(unix)]
        dirs.mode(0o700);
        dirs.create(parent)?;

        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let (tmp, mut file) = loop {
            let mut tmp_name = name.to_os_string();
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            tmp_name.push(format!(".tmp-{}-{id}", std::process::id()));
            let tmp = parent.join(tmp_name);
            match opts.open(&tmp) {
                Ok(file) => break (tmp, file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        };

        let written = (|| {
            #[cfg(unix)]
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(bytes)?;
            file.sync_all()
        })();
        drop(file);
        if let Err(err) = written.and_then(|()| rename_replace(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        #[cfg(unix)]
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
        Ok(())
    };
    write().with_context(|| format!("writing {}", path.display()))
}

fn random_hex<const N: usize>() -> String {
    let bytes: [u8; N] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(target_os = "linux")]
fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A device name as given, trimmed, if it is 1 to 48 characters with no control characters.
pub fn valid_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        bail!("a name has to be 1 to {MAX_NAME_CHARS} characters, without control characters");
    }
    Ok(name.to_string())
}

/// This host's stable id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostIdentity {
    pub host_id: String,
}

impl HostIdentity {
    /// The id as the 16 bytes its hex stands for, as discovery and pairing packets carry it. The id is checked to be
    /// 32 lowercase hex characters when it is loaded or made; anything else would read as zeros.
    #[cfg(target_os = "linux")]
    pub fn host_id_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        if is_lower_hex(&self.host_id, 32) {
            for (byte, pair) in out.iter_mut().zip(self.host_id.as_bytes().as_chunks::<2>().0) {
                *byte = std::str::from_utf8(pair).ok().and_then(|h| u8::from_str_radix(h, 16).ok()).unwrap_or(0);
            }
        }
        out
    }

    /// `~/.config/streamdeck/host-id`, made on first use.
    pub fn load_or_create() -> Result<Self> {
        Self::load_or_create_at(&config_dir().join("host-id"))
    }

    /// The id in `path`; a new one is written there when the file is missing or does not hold one.
    pub fn load_or_create_at(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) if is_lower_hex(text.trim(), 32) => return Ok(Self { host_id: text.trim().to_string() }),
            Ok(_) => log::warn!("{} does not hold a host id; making a new one", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
        let host_id = random_hex::<16>();
        write_private_atomic(path, format!("{host_id}\n").as_bytes())?;
        log::info!("Made this host's id in {}", path.display());
        Ok(Self { host_id })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    SteamDeck,
    Desktop,
    Other,
}

/// A paired device as stored, key included. Its `Debug` leaves the key out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeDevice {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub key: String,
    pub paired_at: u64,
    pub last_seen_at: u64,
    #[serde(default)]
    pub last_addr: Option<String>,
}

impl std::fmt::Debug for NativeDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeDevice")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("key", &"<redacted>")
            .field("paired_at", &self.paired_at)
            .field("last_seen_at", &self.last_seen_at)
            .field("last_addr", &self.last_addr)
            .finish()
    }
}

/// What may be shown of a device: everything but its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativeDeviceInfo {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub paired_at: u64,
    pub last_seen_at: u64,
    pub last_addr: Option<String>,
}

impl From<&NativeDevice> for NativeDeviceInfo {
    fn from(d: &NativeDevice) -> Self {
        Self {
            id: d.id.clone(),
            name: d.name.clone(),
            kind: d.kind,
            paired_at: d.paired_at,
            last_seen_at: d.last_seen_at,
            last_addr: d.last_addr.clone(),
        }
    }
}

/// Who a request came from, and the key to sign the reply with. Its `Debug` leaves the key out.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthMatch {
    /// `None`: the shared (legacy) PSK.
    pub device_id: Option<String>,
    pub device_name: String,
    pub key: String,
}

impl std::fmt::Debug for AuthMatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthMatch")
            .field("device_id", &self.device_id)
            .field("device_name", &self.device_name)
            .field("key", &"<redacted>")
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct DeviceFile {
    version: u32,
    devices: Vec<NativeDevice>,
}

const FILE_VERSION: u32 = 1;

#[derive(Debug, Default)]
pub struct DeviceStore {
    /// `None`: kept in memory only.
    path: Option<PathBuf>,
    devices: Vec<NativeDevice>,
    /// The file could not be read or parsed: it is moved aside before the first write.
    corrupt: bool,
    /// When each device's `last_seen_at` last reached the disk.
    seen_saved_at: HashMap<String, u64>,
}

impl DeviceStore {
    /// `~/.config/streamdeck/devices.json`.
    pub fn load() -> Self {
        Self::load_from(config_dir().join("devices.json"))
    }

    pub fn load_from(path: PathBuf) -> Self {
        let mut store = Self { path: Some(path.clone()), ..Self::default() };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return store,
            Err(e) => {
                log::warn!("Could not read {}: {e}; no paired devices until it is fixed", path.display());
                store.corrupt = true;
                return store;
            }
        };
        let file = match serde_json::from_str::<DeviceFile>(&text) {
            Ok(file) => file,
            Err(e) => {
                log::warn!("{} is damaged ({e}); no paired devices until it is fixed", path.display());
                store.corrupt = true;
                return store;
            }
        };
        for device in file.devices {
            let valid = is_lower_hex(&device.id, 16)
                && is_lower_hex(&device.key, 64)
                && valid_name(&device.name).is_ok_and(|n| n == device.name);
            if !valid {
                log::warn!("{}: skipped a damaged device entry", path.display());
            } else if store.devices.iter().any(|d| d.id == device.id) {
                log::warn!("{}: skipped a second device with id {}", path.display(), device.id);
            } else if store.devices.len() >= MAX_NATIVE_DEVICES {
                log::warn!("{}: more than {MAX_NATIVE_DEVICES} devices; skipped the rest", path.display());
                break;
            } else {
                store.devices.push(device);
            }
        }
        store
    }

    /// Writes `devices` and makes them the store's, or changes nothing.
    fn commit(&mut self, devices: Vec<NativeDevice>) -> Result<()> {
        if let Some(path) = &self.path {
            if self.corrupt {
                let mut aside = path.as_os_str().to_os_string();
                aside.push(".corrupt");
                match std::fs::rename(path, &aside) {
                    Ok(()) => log::warn!("Moved the damaged {} to {}", path.display(), Path::new(&aside).display()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("moving the damaged {} aside", path.display())),
                }
                self.corrupt = false;
            }
            let file = DeviceFile { version: FILE_VERSION, devices };
            let text = serde_json::to_string_pretty(&file).context("encoding the paired devices")?;
            write_private_atomic(path, text.as_bytes())?;
            self.devices = file.devices;
        } else {
            self.devices = devices;
        }
        Ok(())
    }

    /// Which paired device (or the shared PSK) `verify` accepts. Every device's key is tried, also after a match,
    /// so the time taken does not tell which one matched. A device's key wins over the shared PSK.
    pub fn authenticate(&self, legacy_psk: &str, verify: impl Fn(&str) -> bool) -> Option<AuthMatch> {
        let mut found: Option<&NativeDevice> = None;
        for device in &self.devices {
            if verify(&device.key) && found.is_none() {
                found = Some(device);
            }
        }
        let legacy = !legacy_psk.is_empty() && verify(legacy_psk);
        match found {
            Some(d) => Some(AuthMatch { device_id: Some(d.id.clone()), device_name: d.name.clone(), key: d.key.clone() }),
            None if legacy => Some(AuthMatch {
                device_id: None,
                device_name: LEGACY_DEVICE_NAME.to_string(),
                key: legacy_psk.to_string(),
            }),
            None => None,
        }
    }

    /// Pairs a new device and returns it with its key, which only it gets to see (native pairing hands it over, sealed
    /// under that exchange's keys; see `crate::pairing`).
    #[cfg(target_os = "linux")]
    pub fn add_device(&mut self, name: &str, kind: DeviceKind, addr: Option<&str>) -> Result<(NativeDeviceInfo, String)> {
        let name = valid_name(name)?;
        if self.devices.len() >= MAX_NATIVE_DEVICES {
            bail!("already {MAX_NATIVE_DEVICES} paired devices; remove one first");
        }
        let id = loop {
            let id = random_hex::<8>();
            if !self.devices.iter().any(|d| d.id == id) {
                break id;
            }
        };
        let key = random_hex::<32>();
        let now = now_unix();
        let device = NativeDevice {
            id,
            name,
            kind,
            key: key.clone(),
            paired_at: now,
            last_seen_at: now,
            last_addr: addr.map(str::to_owned),
        };
        let info = NativeDeviceInfo::from(&device);
        let mut devices = self.devices.clone();
        devices.push(device);
        self.commit(devices)?;
        self.seen_saved_at.insert(info.id.clone(), now);
        Ok((info, key))
    }

    pub fn list_devices(&self) -> Vec<NativeDeviceInfo> {
        self.devices.iter().map(NativeDeviceInfo::from).collect()
    }

    #[cfg(target_os = "linux")]
    pub fn get(&self, id: &str) -> Option<NativeDeviceInfo> {
        self.devices.iter().find(|d| d.id == id).map(NativeDeviceInfo::from)
    }

    /// False when no device has `id`; an error for a bad name or a failed write (nothing changes then).
    #[cfg(target_os = "linux")]
    pub fn rename_device(&mut self, id: &str, new_name: &str) -> Result<bool> {
        let name = valid_name(new_name)?;
        let Some(index) = self.devices.iter().position(|d| d.id == id) else { return Ok(false) };
        let mut devices = self.devices.clone();
        devices[index].name = name;
        self.commit(devices)?;
        Ok(true)
    }

    /// False when no device has `id`. Its key stops working at once.
    #[cfg(target_os = "linux")]
    pub fn remove_device(&mut self, id: &str) -> Result<bool> {
        let Some(index) = self.devices.iter().position(|d| d.id == id) else { return Ok(false) };
        let mut devices = self.devices.clone();
        devices.remove(index);
        self.commit(devices)?;
        self.seen_saved_at.remove(id);
        Ok(true)
    }

    /// Notes that device `id` was heard from `addr`. Kept in memory at once, written at most once a minute per device.
    /// True when it was written.
    pub fn touch_last_seen(&mut self, id: &str, addr: Option<&str>, now_unix: u64) -> Result<bool> {
        let Some(index) = self.devices.iter().position(|d| d.id == id) else { return Ok(false) };
        let device = &mut self.devices[index];
        device.last_seen_at = now_unix;
        if let Some(addr) = addr {
            device.last_addr = Some(addr.to_string());
        }
        let due = self.seen_saved_at.get(id).is_none_or(|&at| now_unix.saturating_sub(at) >= LAST_SEEN_SAVE_EVERY);
        if !due {
            return Ok(false);
        }
        self.commit(self.devices.clone())?;
        self.seen_saved_at.insert(id.to_string(), now_unix);
        Ok(true)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("streamdeck-devices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn host_id_is_made_once_private_and_kept() {
        let dir = temp_dir("host-id");
        let path = dir.join("streamdeck").join("host-id");
        let first = HostIdentity::load_or_create_at(&path).unwrap();
        assert!(is_lower_hex(&first.host_id, 32), "{}", first.host_id);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(HostIdentity::load_or_create_at(&path).unwrap(), first, "stable across restarts");
        let hex: String = first.host_id_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, first.host_id, "the bytes are what the hex stands for");
        // Junk in the file is replaced by a new id.
        std::fs::write(&path, "not an id\n").unwrap();
        let second = HostIdentity::load_or_create_at(&path).unwrap();
        assert_ne!(second, first);
        assert!(is_lower_hex(&second.host_id, 32));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn devices_are_added_renamed_removed_and_kept_private() {
        let dir = temp_dir("crud");
        let path = dir.join("devices.json");
        let mut store = DeviceStore::load_from(path.clone());
        assert!(store.list_devices().is_empty(), "a missing file is an empty store");
        let (deck, key) = store.add_device("  Steam Deck  ", DeviceKind::SteamDeck, Some("192.168.5.20:40000")).unwrap();
        assert_eq!(deck.name, "Steam Deck");
        assert!(is_lower_hex(&deck.id, 16) && is_lower_hex(&key, 64));
        assert_eq!(mode(&path), 0o600);
        let (laptop, laptop_key) = store.add_device("Laptop", DeviceKind::Desktop, None).unwrap();
        assert_ne!(key, laptop_key);

        let reloaded = DeviceStore::load_from(path.clone());
        assert_eq!(reloaded.list_devices(), store.list_devices(), "round trip");

        assert!(store.rename_device(&deck.id, "Living room Deck").unwrap());
        assert!(!store.rename_device("0000000000000000", "Nobody").unwrap());
        assert!(store.rename_device(&deck.id, "").is_err());
        assert!(store.rename_device(&deck.id, "bad\nname").is_err());
        assert!(store.rename_device(&deck.id, &"x".repeat(49)).is_err());
        assert!(store.rename_device(&deck.id, &"é".repeat(48)).unwrap(), "48 characters, not bytes");
        assert!(store.rename_device(&deck.id, "Living room Deck").unwrap());
        assert_eq!(DeviceStore::load_from(path.clone()).get(&deck.id).unwrap().name, "Living room Deck");

        assert!(store.remove_device(&laptop.id).unwrap());
        assert!(!store.remove_device(&laptop.id).unwrap());
        let reloaded = DeviceStore::load_from(path.clone());
        assert_eq!(reloaded.list_devices().len(), 1);
        assert!(reloaded.authenticate("", |k| k == laptop_key).is_none(), "a removed key no longer works");
        assert!(!dir.join("devices.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_most_32_devices() {
        let mut store = DeviceStore::default();
        for i in 0..MAX_NATIVE_DEVICES {
            store.add_device(&format!("Deck {i}"), DeviceKind::SteamDeck, None).unwrap();
        }
        assert!(store.add_device("One too many", DeviceKind::Other, None).is_err());
        assert_eq!(store.list_devices().len(), MAX_NATIVE_DEVICES);
    }

    #[test]
    fn a_damaged_file_fails_closed_and_is_kept_until_the_next_change() {
        let dir = temp_dir("corrupt");
        let path = dir.join("devices.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let mut store = DeviceStore::load_from(path.clone());
        assert!(store.list_devices().is_empty());
        assert!(store.authenticate("", |_| true).is_none(), "no device from a damaged file");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json", "left alone");
        store.add_device("Deck", DeviceKind::SteamDeck, None).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("devices.json.corrupt")).unwrap(), "{ not json");
        assert_eq!(DeviceStore::load_from(path.clone()).list_devices().len(), 1);

        // Damaged entries in a good file are skipped, the rest kept.
        let good = DeviceStore::load_from(path.clone()).devices[0].clone();
        let bad_key = NativeDevice { id: "1111111111111111".into(), key: "short".into(), ..good.clone() };
        let bad_name = NativeDevice { id: "2222222222222222".into(), name: "a\u{7}b".into(), ..good.clone() };
        let file = DeviceFile { version: 1, devices: vec![good.clone(), bad_key, bad_name, good.clone()] };
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(DeviceStore::load_from(path.clone()).list_devices(), vec![NativeDeviceInfo::from(&good)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn authenticates_each_device_by_its_key_and_falls_back_to_the_psk() {
        let mut store = DeviceStore::default();
        let (deck, deck_key) = store.add_device("Deck", DeviceKind::SteamDeck, None).unwrap();
        let (_, laptop_key) = store.add_device("Laptop", DeviceKind::Desktop, None).unwrap();
        let tried = std::cell::RefCell::new(Vec::new());
        let by = |key: &str| {
            tried.borrow_mut().clear();
            let key = key.to_string();
            store.authenticate("legacy-psk", |k| {
                tried.borrow_mut().push(k.to_string());
                k == key
            })
        };
        let m = by(&deck_key).unwrap();
        assert_eq!((m.device_id.as_deref(), m.device_name.as_str(), m.key.as_str()), (Some(deck.id.as_str()), "Deck", deck_key.as_str()));
        assert_eq!(tried.borrow().len(), 3, "every key is tried, also after a match");
        assert_eq!(by(&laptop_key).unwrap().device_name, "Laptop");
        let legacy = by("legacy-psk").unwrap();
        assert_eq!((legacy.device_id, legacy.device_name.as_str(), legacy.key.as_str()), (None, LEGACY_DEVICE_NAME, "legacy-psk"));
        assert!(by("wrong").is_none());
        assert!(!format!("{m:?}").contains(&deck_key), "Debug leaves the key out");
        assert!(!format!("{:?}", store.devices[0]).contains(&deck_key));
    }

    #[test]
    fn public_views_never_carry_the_key() {
        let mut store = DeviceStore::default();
        let (info, key) = store.add_device("Deck", DeviceKind::SteamDeck, None).unwrap();
        let json = serde_json::to_string(&store.list_devices()).unwrap();
        assert!(!json.contains(&key) && !json.contains("\"key\""), "{json}");
        assert!(json.contains("\"kind\":\"steam_deck\""), "{json}");
        let one = serde_json::to_value(&info).unwrap();
        assert_eq!(one.get("key"), None);
        for (kind, text) in [(DeviceKind::SteamDeck, "\"steam_deck\""), (DeviceKind::Desktop, "\"desktop\""), (DeviceKind::Other, "\"other\"")] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), text);
        }
    }

    #[test]
    fn last_seen_reaches_the_disk_at_most_once_a_minute() {
        let dir = temp_dir("seen");
        let path = dir.join("devices.json");
        let mut store = DeviceStore::load_from(path.clone());
        let (deck, _) = store.add_device("Deck", DeviceKind::SteamDeck, None).unwrap();
        let t = deck.paired_at;
        assert!(!store.touch_last_seen(&deck.id, Some("192.168.5.20:1"), t + 10).unwrap(), "just written at pairing");
        assert_eq!(store.get(&deck.id).unwrap().last_seen_at, t + 10, "but kept in memory");
        assert_eq!(DeviceStore::load_from(path.clone()).get(&deck.id).unwrap().last_seen_at, t);
        assert!(store.touch_last_seen(&deck.id, Some("192.168.5.20:2"), t + 60).unwrap());
        let on_disk = DeviceStore::load_from(path.clone()).get(&deck.id).unwrap();
        assert_eq!((on_disk.last_seen_at, on_disk.last_addr.as_deref()), (t + 60, Some("192.168.5.20:2")));
        assert!(!store.touch_last_seen(&deck.id, None, t + 119).unwrap());
        assert!(store.touch_last_seen(&deck.id, None, t + 120).unwrap());
        assert!(!store.touch_last_seen("ffffffffffffffff", None, t + 500).unwrap(), "unknown device");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(unix)]
    #[test]
    fn atomic_writes_are_private_and_leave_no_temporary_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = temp_dir("atomic");
        let nested = dir.join("nested");
        let path = nested.join("file");
        write_private_atomic(&path, b"initial").unwrap();
        assert_eq!(
            std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let other = dir.join("other");
        std::fs::write(&other, b"untouched").unwrap();
        let stale = nested.join("file.tmp");
        symlink(&other, &stale).unwrap();
        let payloads: Vec<_> = (0..8).map(|byte| vec![byte; 4096]).collect();
        let barrier = std::sync::Barrier::new(payloads.len());
        std::thread::scope(|scope| {
            for payload in &payloads {
                let (path, barrier) = (&path, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    write_private_atomic(path, payload).unwrap();
                });
            }
        });
        assert!(payloads.contains(&std::fs::read(&path).unwrap()));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&other).unwrap(), b"untouched");
        assert_eq!(std::fs::read_link(&stale).unwrap(), other);
        assert!(write_private_atomic(&nested, b"cannot replace directory").is_err());
        assert_eq!(std::fs::read_dir(&nested).unwrap().count(), 2);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
