//! Release discovery, authenticated OTA downloads, and executable replacement.

use anyhow::{Context, Result, bail, ensure};
use ring::digest;
use std::cmp::Ordering;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

pub const DEFAULT_RELEASES_API: &str =
    "https://api.github.com/repos/gleebly/StreamDeck/releases/latest";
pub const DEVICE_AUTH_WINDOW_SECS: u64 = 300;
const MAX_RELEASE_BYTES: usize = 2 * 1024 * 1024;
const MAX_BINARY_BYTES: usize = 256 * 1024 * 1024;
const MAX_CURL_METADATA_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(version: &str) -> Result<Self> {
        fn valid_identifiers(value: &str) -> bool {
            value.split('.').all(|id| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        }

        fn core_number(value: &str) -> Result<u64> {
            ensure!(
                numeric(value) && !leading_zero(value),
                "invalid SemVer number"
            );
            value.parse().context("SemVer number out of range")
        }

        let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
        let version = if let Some((version, build)) = version.split_once('+') {
            ensure!(valid_identifiers(build), "invalid SemVer build metadata");
            version
        } else {
            version
        };
        let (core, pre) = if let Some((core, pre)) = version.split_once('-') {
            ensure!(
                valid_identifiers(pre) && !pre.split('.').any(|id| numeric(id) && leading_zero(id)),
                "invalid SemVer prerelease"
            );
            (core, Some(pre.to_owned()))
        } else {
            (version, None)
        };
        let mut parts = core.split('.');
        let major = core_number(parts.next().unwrap_or_default())?;
        let minor = core_number(parts.next().unwrap_or_default())?;
        let patch = core_number(parts.next().unwrap_or_default())?;
        ensure!(parts.next().is_none(), "expected three SemVer numbers");
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    pub fn is_newer_than(&self, other: &Self) -> bool {
        self > other
    }
}

fn numeric(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn leading_zero(id: &str) -> bool {
    id.len() > 1 && id.starts_with('0')
}

fn prerelease_key(id: &str) -> (bool, usize, &str) {
    if numeric(id) {
        (false, id.len(), id)
    } else {
        (true, 0, id)
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a
                    .split('.')
                    .map(prerelease_key)
                    .cmp(b.split('.').map(prerelease_key)),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateTarget {
    LinuxX86_64,
    LinuxAarch64,
    WindowsX86_64,
}

impl UpdateTarget {
    pub fn current() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => Some(Self::LinuxX86_64),
            ("linux", "aarch64") => Some(Self::LinuxAarch64),
            ("windows", "x86_64") => Some(Self::WindowsX86_64),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "linux-x86_64",
            Self::LinuxAarch64 => "linux-aarch64",
            Self::WindowsX86_64 => "windows-x86_64",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateComponent {
    Host,
    Client,
    Desktop,
}

impl UpdateComponent {
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::Host => "streamdeck-host",
            Self::Client => "streamdeck-client",
            Self::Desktop => "streamdeck-desktop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: SemVer,
    pub name: Option<String>,
    pub body: Option<String>,
    pub html_url: Option<String>,
    pub assets: Vec<ReleaseAsset>,
}

pub fn parse_github_release_json(json: &str) -> Result<ReleaseInfo> {
    ensure!(
        json.len() <= MAX_RELEASE_BYTES,
        "release JSON exceeds size limit"
    );
    let mut reader = json::Reader::new(json);
    let mut tag_name = None;
    let mut name = None;
    let mut body = None;
    let mut html_url = None;
    let mut assets = None;
    reader.object(|reader, key| match key {
        "tag_name" => set_once(&mut tag_name, reader.string()?, key),
        "name" => set_once(&mut name, reader.optional_string()?, key),
        "body" => set_once(&mut body, reader.optional_string()?, key),
        "html_url" => set_once(&mut html_url, reader.optional_string()?, key),
        "assets" => {
            let mut entries = Vec::new();
            reader.array(|reader| {
                let mut name = None;
                let mut browser_download_url = None;
                let mut size = None;
                reader.object(|reader, key| match key {
                    "name" => set_once(&mut name, reader.string()?, key),
                    "browser_download_url" => {
                        set_once(&mut browser_download_url, reader.string()?, key)
                    }
                    "size" => set_once(&mut size, reader.number()?.parse::<u64>()?, key),
                    _ => reader.skip_value(3),
                })?;
                entries.push(ReleaseAsset {
                    name: name.context("asset is missing name")?,
                    browser_download_url: browser_download_url
                        .context("asset is missing download URL")?,
                    size: size.context("asset is missing size")?,
                });
                Ok(())
            })?;
            set_once(&mut assets, entries, key)
        }
        _ => reader.skip_value(1),
    })?;
    reader.finish()?;
    let tag_name = tag_name.context("release is missing tag_name")?;
    let version = SemVer::parse(&tag_name).context("invalid release tag")?;
    Ok(ReleaseInfo {
        tag_name,
        version,
        name: name.flatten(),
        body: body.flatten(),
        html_url: html_url.flatten(),
        assets: assets.context("release is missing assets")?,
    })
}

fn set_once<T>(slot: &mut Option<T>, value: T, key: &str) -> Result<()> {
    ensure!(slot.is_none(), "duplicate JSON field {key}");
    *slot = Some(value);
    Ok(())
}

pub fn parse_checksums_file(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_start_matches([' ', '\t']);
            let (hash, filename) = line.split_once([' ', '\t'])?;
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            // GNU format marks text mode with a space and binary mode with '*'.
            let filename = filename.strip_prefix([' ', '*'])?;
            (!filename.is_empty()).then(|| (hash.to_ascii_lowercase(), filename.to_owned()))
        })
        .collect()
}

pub fn select_asset_for(
    release: &ReleaseInfo,
    component: UpdateComponent,
    target: UpdateTarget,
) -> Option<&ReleaseAsset> {
    let binary = component.binary_name();
    let platform = target.as_str();
    release
        .assets
        .iter()
        .filter_map(|asset| {
            let (stem, archive) = if let Some(stem) = asset.name.strip_suffix(".tar.gz") {
                (stem, true)
            } else if target == UpdateTarget::WindowsX86_64 {
                (
                    asset.name.strip_suffix(".exe").unwrap_or(&asset.name),
                    false,
                )
            } else {
                (asset.name.as_str(), false)
            };
            if stem == binary && !archive {
                let rank = if asset.name.ends_with(".exe") { 4 } else { 5 };
                return Some((rank, asset));
            }
            let suffix = stem.strip_prefix(binary)?.strip_prefix('-')?;
            let versioned = if suffix == platform {
                false
            } else {
                let version = suffix.strip_suffix(platform)?.strip_suffix('-')?;
                SemVer::parse(version).ok()?;
                true
            };
            let rank = u8::from(versioned) + if archive { 2 } else { 0 };
            Some((rank, asset))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, asset)| asset)
}

pub fn select_checksum_asset<'a>(
    release: &'a ReleaseInfo,
    preferred_names: &[&str],
) -> Option<&'a ReleaseAsset> {
    preferred_names.iter().find_map(|name| {
        release
            .assets
            .iter()
            .find(|asset| asset.name.eq_ignore_ascii_case(name))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedHash {
    Sha256([u8; 32]),
    Blake3([u8; 32]),
}

impl ExpectedHash {
    pub fn from_hex_sha256(hex: &str) -> Result<Self> {
        Ok(Self::Sha256(decode_hex_32(hex)?))
    }

    pub fn from_hex_blake3(hex: &str) -> Result<Self> {
        Ok(Self::Blake3(decode_hex_32(hex)?))
    }

    fn verify_file(self, path: &Path) -> Result<()> {
        let (actual, expected) = match self {
            Self::Sha256(expected) => (sha256_file(path)?, expected),
            Self::Blake3(expected) => (blake3_file(path)?, expected),
        };
        ensure!(actual == expected, "downloaded binary hash mismatch");
        Ok(())
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 15)]));
    }
    hex
}

pub fn hex_decode(hex: &str) -> Result<Vec<u8>> {
    fn digit(byte: u8) -> Result<u8> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => bail!("invalid hexadecimal digit"),
        }
    }

    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    ensure!(remainder.is_empty(), "odd hexadecimal length");
    pairs
        .iter()
        .map(|pair| Ok(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32]> {
    ensure!(hex.len() == 64, "expected a 32-byte hexadecimal value");
    hex_decode(hex)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid hash length"))
}

fn read_file_chunks(path: &Path, mut consume: impl FnMut(&[u8])) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .with_context(|| format!("read {}", path.display()))?;
        if count == 0 {
            return Ok(());
        }
        consume(&buffer[..count]);
    }
}

pub fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let mut hash = digest::Context::new(&digest::SHA256);
    read_file_chunks(path, |bytes| hash.update(bytes))?;
    Ok(hash.finish().as_ref().try_into()?)
}

pub fn blake3_file(path: &Path) -> Result<[u8; 32]> {
    let mut hash = blake3::Hasher::new();
    read_file_chunks(path, |bytes| {
        hash.update(bytes);
    })?;
    Ok(*hash.finalize().as_bytes())
}

pub fn validate_executable_magic(path: &Path) -> Result<()> {
    ensure!(
        path.metadata()?.is_file(),
        "executable must be a regular file"
    );
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic)
        .context("truncated executable header")?;
    #[cfg(windows)]
    ensure!(magic.starts_with(b"MZ"), "invalid Windows executable magic");
    #[cfg(unix)]
    ensure!(&magic == b"\x7fELF", "invalid ELF executable magic");
    #[cfg(not(any(unix, windows)))]
    bail!("executable validation is unsupported on this platform");
    #[cfg(any(unix, windows))]
    Ok(())
}

fn device_auth_tag(device_id: &str, key: &[u8; 32], unix_ts: u64) -> blake3::Hash {
    let input = format!("streamdeck-ota-auth-v1|{device_id}|{unix_ts}");
    blake3::keyed_hash(key, input.as_bytes())
}

pub fn make_device_auth_header(device_id: &str, key_bytes: &[u8; 32], unix_ts: u64) -> String {
    let tag = device_auth_tag(device_id, key_bytes, unix_ts);
    format!("Device {device_id}:{unix_ts}:{}", tag.to_hex())
}

pub fn verify_device_auth_header<F>(header: &str, now_unix: u64, lookup_key: F) -> Option<String>
where
    F: FnOnce(&str) -> Option<[u8; 32]>,
{
    let (id, fields) = header.strip_prefix("Device ")?.split_once(':')?;
    let (timestamp, encoded_tag) = fields.split_once(':')?;
    if id.is_empty()
        || id.bytes().any(|b| b.is_ascii_control())
        || !numeric(timestamp)
        || leading_zero(timestamp)
    {
        return None;
    }
    let unix_ts = timestamp.parse().ok()?;
    if now_unix.abs_diff(unix_ts) > DEVICE_AUTH_WINDOW_SECS {
        return None;
    }
    let tag = blake3::Hash::from_bytes(decode_hex_32(encoded_tag).ok()?);
    let key = lookup_key(id)?;
    // blake3::Hash equality compares all 32 bytes in constant time.
    (tag == device_auth_tag(id, &key, unix_ts)).then(|| id.to_owned())
}

pub fn fetch_latest_release(url_override: Option<&str>) -> Result<ReleaseInfo> {
    let env_url = std::env::var("STREAMDECK_UPDATE_URL")
        .ok()
        .filter(|url| !url.is_empty());
    let override_url = url_override.or(env_url.as_deref());
    let user_agent = concat!("StreamDeck-Updater/", env!("CARGO_PKG_VERSION"));
    let json = fetch_text_url(
        override_url.unwrap_or(DEFAULT_RELEASES_API),
        MAX_RELEASE_BYTES,
        &[
            ("Accept", "application/vnd.github+json"),
            ("User-Agent", user_agent),
        ],
        override_url.is_some(),
        None,
    )?;
    parse_github_release_json(&json)
}

/// Fetches bounded UTF-8 text. A LAN certificate pin requires curl with certificate reporting
/// and public-key pinning support, and applies only to HTTPS on a local peer.
pub fn fetch_text_url(
    url: &str,
    max_bytes: usize,
    extra_headers: &[(&str, &str)],
    allow_local_override: bool,
    tls_pin_sha256: Option<[u8; 32]>,
) -> Result<String> {
    let mut bytes = Vec::new();
    fetch_url(
        url,
        max_bytes,
        extra_headers,
        allow_local_override,
        tls_pin_sha256,
        &mut bytes,
    )?;
    String::from_utf8(bytes).context("downloaded text is not UTF-8")
}

/// Writes a new staged executable and removes it if the transfer or verification fails.
pub fn download_verified_binary(
    url: &str,
    dest_tmp: &Path,
    expected_hash: ExpectedHash,
    extra_headers: &[(&str, &str)],
    allow_local_tls_pin: Option<[u8; 32]>,
) -> Result<()> {
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(dest_tmp)
        .with_context(|| format!("create {}", dest_tmp.display()))?;
    let result = fetch_url(
        url,
        MAX_BINARY_BYTES,
        extra_headers,
        cfg!(test),
        allow_local_tls_pin,
        &mut file,
    );
    drop(file);
    let result = result.and_then(|()| {
        expected_hash.verify_file(dest_tmp)?;
        validate_executable_magic(dest_tmp)
    });
    if result.is_err() {
        remove_update_file(dest_tmp);
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlKind {
    Https { local: bool },
    LoopbackHttp,
    File,
}

fn classify_url(url: &str, allow_local_override: bool) -> Result<UrlKind> {
    ensure!(
        !url.bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'\\'),
        "invalid update URL"
    );
    let (scheme, rest) = url.split_once("://").context("missing update URL scheme")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if scheme == "file" {
        ensure!(
            allow_local_override
                && (authority.is_empty() || authority == "localhost")
                && rest[authority.len()..].starts_with('/'),
            "file URLs require an explicit local override"
        );
        return Ok(UrlKind::File);
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed
            .split_once(']')
            .context("invalid IPv6 update URL")?;
        ensure!(
            host.parse::<std::net::Ipv6Addr>().is_ok(),
            "invalid IPv6 update host"
        );
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':').context("invalid update URL port")?)
        };
        (host, port)
    } else if let Some((host, port)) = authority.split_once(':') {
        (host, Some(port))
    } else {
        (authority, None)
    };
    ensure!(
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b)),
        "invalid update URL host"
    );
    if let Some(port) = port {
        ensure!(
            numeric(port) && port.parse::<u16>().is_ok_and(|port| port != 0),
            "invalid update URL port"
        );
    }
    let localhost = host.eq_ignore_ascii_case("localhost");
    let ip = host.parse::<IpAddr>().ok();
    match scheme {
        "https" => {
            let local = localhost
                || match ip {
                    Some(IpAddr::V4(ip)) => {
                        let [a, b, ..] = ip.octets();
                        ip.is_loopback()
                            || ip.is_private()
                            || ip.is_link_local()
                            || (a == 100 && (64..=127).contains(&b))
                    }
                    Some(IpAddr::V6(ip)) => {
                        ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
                    }
                    None => false,
                };
            Ok(UrlKind::Https { local })
        }
        "http"
            if allow_local_override
                && (localhost
                    || host == "127.0.0.1"
                    || ip == Some(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST))) =>
        {
            Ok(UrlKind::LoopbackHttp)
        }
        _ => bail!("update URL must use HTTPS or an explicitly enabled local override"),
    }
}

fn curl_command(kind: UrlKind, timeout: u32) -> Command {
    let mut command = Command::new("curl");
    command
        .args([
            "--disable",
            "--globoff",
            "--silent",
            "--show-error",
            "--max-time",
        ])
        .arg(timeout.to_string());
    match kind {
        UrlKind::Https { local } => {
            command.args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"]);
            if local {
                command.args(["--noproxy", "*"]);
            }
        }
        UrlKind::LoopbackHttp => {
            command.args(["--proto", "=http", "--noproxy", "*"]);
        }
        UrlKind::File => {
            command.args(["--proto", "=file"]);
        }
    }
    command
}

const CURL_STATUS: &str = "\nstreamdeck-http-status:";
const CURL_REPORT: &str = "%{stderr}\nstreamdeck-http-status:%{response_code}\n";
const CURL_CERT_REPORT: &str = "%{stderr}\nstreamdeck-http-status:%{response_code}\n%{certs}";

fn fetch_url(
    url: &str,
    max_bytes: usize,
    extra_headers: &[(&str, &str)],
    allow_local_override: bool,
    tls_pin: Option<[u8; 32]>,
    destination: &mut impl Write,
) -> Result<()> {
    let kind = classify_url(url, allow_local_override)?;
    let timeout = if max_bytes > MAX_RELEASE_BYTES {
        120
    } else {
        15
    };
    let mut command = curl_command(kind, timeout);
    command
        .args(["--fail", "--max-filesize"])
        .arg(max_bytes.to_string());

    let mut headers = String::new();
    for &(name, value) in extra_headers {
        ensure!(
            !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !value.bytes().any(|b| b.is_ascii_control()),
            "invalid update request header"
        );
        headers.push_str(name);
        headers.push_str(": ");
        headers.push_str(value);
        headers.push('\n');
    }

    if let Some(pin) = tls_pin {
        ensure!(
            kind == (UrlKind::Https { local: true }),
            "certificate pins require a local HTTPS peer"
        );
        let public_key_pin = probe_peer_key(url, pin)?;
        // Curl checks this key during the TLS handshake, before sending any headers.
        command.args(["--insecure", "--pinnedpubkey", &public_key_pin]);
    } else if matches!(kind, UrlKind::Https { .. })
        && extra_headers.iter().all(|(name, _)| {
            name.eq_ignore_ascii_case("Accept") || name.eq_ignore_ascii_case("User-Agent")
        })
    {
        command.args(["--location", "--max-redirs", "5"]);
    }

    let report = if tls_pin.is_some() {
        CURL_CERT_REPORT
    } else {
        CURL_REPORT
    };
    command.args(["--write-out", report, "--url", url]);
    let metadata = run_curl(&mut command, max_bytes, headers.as_bytes(), destination)?;
    let (status, certs) = curl_report(&metadata)?;
    if kind != UrlKind::File {
        ensure!(
            (200..300).contains(&status),
            "unexpected update HTTP status {status}"
        );
    }
    if let Some(pin) = tls_pin {
        verified_peer_certificate(certs, pin)?;
    }
    Ok(())
}

fn run_curl(
    command: &mut Command,
    max_bytes: usize,
    headers: &[u8],
    destination: &mut impl Write,
) -> Result<Vec<u8>> {
    if headers.is_empty() {
        command.stdin(Stdio::null());
    } else {
        // Keep device credentials off the curl process command line.
        command.args(["--header", "@-"]).stdin(Stdio::piped());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start system curl")?;
    let mut stdout = child.stdout.take().context("missing curl response pipe")?;
    let stderr = child.stderr.take().context("missing curl status pipe")?;
    let stdin = child.stdin.take();
    std::thread::scope(|scope| {
        let sent = stdin.map(|mut stdin| scope.spawn(move || stdin.write_all(headers)));
        let metadata = scope.spawn(move || {
            let mut bytes = Vec::new();
            stderr
                .take(MAX_CURL_METADATA_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() <= MAX_CURL_METADATA_BYTES,
                "curl metadata exceeds size limit"
            );
            Ok::<_, anyhow::Error>(bytes)
        });
        let copied = (|| -> Result<()> {
            io::copy(&mut (&mut stdout).take(max_bytes as u64), destination)?;
            ensure!(
                stdout.read(&mut [0])? == 0,
                "download exceeds {max_bytes} bytes"
            );
            Ok(())
        })();
        if copied.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().context("wait for system curl");
        let metadata = metadata
            .join()
            .map_err(|_| anyhow::anyhow!("curl status reader failed"))?;
        copied?;
        let status = status?;
        let metadata = metadata?;
        if !status.success() {
            let stderr = String::from_utf8_lossy(&metadata);
            let details = stderr.split(CURL_STATUS).next().unwrap_or_default().trim();
            bail!("curl failed ({status}): {details}");
        }
        if let Some(sent) = sent {
            sent.join()
                .map_err(|_| anyhow::anyhow!("curl header writer failed"))??;
        }
        Ok(metadata)
    })
}

fn curl_report(metadata: &[u8]) -> Result<(u16, &str)> {
    let metadata =
        std::str::from_utf8(metadata).context("curl returned invalid transfer metadata")?;
    let (_, report) = metadata
        .split_once(CURL_STATUS)
        .context("missing curl transfer status")?;
    let (status, certs) = report
        .split_once('\n')
        .context("invalid curl transfer status")?;
    Ok((status.trim_end_matches('\r').parse()?, certs))
}

fn probe_peer_key(url: &str, pin: [u8; 32]) -> Result<String> {
    let mut command = curl_command(UrlKind::Https { local: true }, 15);
    // The certificate probe is a HEAD with no caller headers. An OTA endpoint may refuse it.
    command.args([
        "--insecure",
        "--head",
        "--output",
        if cfg!(windows) { "NUL" } else { "/dev/null" },
        "--write-out",
        CURL_CERT_REPORT,
        "--url",
        url,
    ]);
    let metadata = run_curl(&mut command, 0, &[], &mut io::sink())?;
    let (_, certs) = curl_report(&metadata)?;
    let der = verified_peer_certificate(certs, pin)?;
    let spki_sha256 = digest::digest(&digest::SHA256, certificate_spki(&der)?);
    Ok(format!("sha256//{}", base64_encode(spki_sha256.as_ref())))
}

fn verified_peer_certificate(certs: &str, pin: [u8; 32]) -> Result<Vec<u8>> {
    let (_, certificates) = certs.split_once("-----BEGIN CERTIFICATE-----").context(
        "curl did not report a peer certificate (requires a compatible curl with %{certs})",
    )?;
    let (leaf, _) = certificates
        .split_once("-----END CERTIFICATE-----")
        .context("invalid peer certificate PEM")?;
    let der = base64_decode_pem(leaf)?;
    ensure!(
        digest::digest(&digest::SHA256, &der).as_ref() == pin,
        "OTA peer certificate fingerprint mismatch"
    );
    Ok(der)
}

// Returns the complete DER SubjectPublicKeyInfo field for curl's public-key pin.
fn certificate_spki(cert: &[u8]) -> Result<&[u8]> {
    fn take_der<'a>(der: &mut &'a [u8], tag: u8) -> Result<&'a [u8]> {
        ensure!(der.first() == Some(&tag), "unexpected certificate DER tag");
        let length_byte = usize::from(*der.get(1).context("missing certificate DER length")?);
        let (length, header) = if length_byte < 128 {
            (length_byte, 2)
        } else {
            let count = length_byte - 128;
            ensure!((1..=4).contains(&count), "invalid certificate DER length");
            let bytes = der
                .get(2..2 + count)
                .context("truncated certificate DER length")?;
            ensure!(bytes[0] != 0, "noncanonical certificate DER length");
            let length = bytes
                .iter()
                .fold(0usize, |length, &b| (length << 8) | usize::from(b));
            ensure!(length >= 128, "noncanonical certificate DER length");
            (length, 2 + count)
        };
        let end = header
            .checked_add(length)
            .context("certificate DER length overflow")?;
        let data = der
            .get(header..end)
            .context("truncated certificate DER field")?;
        *der = &der[end..];
        Ok(data)
    }

    let mut cert = cert;
    let mut certificate = take_der(&mut cert, 0x30)?;
    ensure!(cert.is_empty(), "unexpected data after DER certificate");
    let mut tbs = take_der(&mut certificate, 0x30)?;
    if tbs.first() == Some(&0xa0) {
        take_der(&mut tbs, 0xa0)?;
    }
    // Serial number, signature algorithm, issuer, validity, subject.
    for tag in [0x02, 0x30, 0x30, 0x30, 0x30] {
        take_der(&mut tbs, tag)?;
    }
    let spki = tbs;
    take_der(&mut tbs, 0x30)?;
    Ok(&spki[..spki.len() - tbs.len()])
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let a = group[0];
        let b = *group.get(1).unwrap_or(&0);
        let c = *group.get(2).unwrap_or(&0);
        for (index, value) in [
            a >> 2,
            (a << 4 | b >> 4) & 63,
            (b << 2 | c >> 6) & 63,
            c & 63,
        ]
        .into_iter()
        .enumerate()
        {
            encoded.push(if index > group.len() {
                '='
            } else {
                char::from(BASE64[usize::from(value)])
            });
        }
    }
    encoded
}

fn base64_decode_pem(pem: &str) -> Result<Vec<u8>> {
    let compact: Vec<u8> = pem.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let (groups, remainder) = compact.as_chunks::<4>();
    ensure!(
        !groups.is_empty() && remainder.is_empty(),
        "invalid peer certificate BASE64 length"
    );
    let mut decoded = Vec::with_capacity(groups.len() * 3);
    let mut groups = groups.iter().peekable();
    while let Some(group) = groups.next() {
        let decode = |byte| {
            BASE64
                .iter()
                .position(|&ch| ch == byte)
                .map(|value| value as u8)
                .context("invalid peer certificate BASE64 digit")
        };
        let a = decode(group[0])?;
        let b = decode(group[1])?;
        decoded.push(a << 2 | b >> 4);
        if group[2] == b'=' {
            ensure!(
                group[3] == b'=' && b & 15 == 0 && groups.peek().is_none(),
                "invalid BASE64 padding"
            );
            break;
        }
        let c = decode(group[2])?;
        decoded.push(b << 4 | c >> 2);
        if group[3] == b'=' {
            ensure!(
                c & 3 == 0 && groups.peek().is_none(),
                "invalid BASE64 padding"
            );
            break;
        }
        decoded.push(c << 6 | decode(group[3])?);
    }
    Ok(decoded)
}

static UPDATE_FILES_LOCK: Mutex<()> = Mutex::new(());

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.file_name().unwrap_or_default());
    name.push(suffix);
    path.with_file_name(name)
}

fn update_parent(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().context("update path has no parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    parent
        .canonicalize()
        .with_context(|| format!("resolve {}", parent.display()))
}

/// Replaces the executable from a verified stage, retaining the previous executable as a backup.
pub fn apply_binary_update(target_exe: &Path, staged_file: &Path) -> Result<()> {
    let _guard = UPDATE_FILES_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let target = update_parent(target_exe)?.join(
        target_exe
            .file_name()
            .context("missing executable filename")?,
    );
    let staged = update_parent(staged_file)?
        .join(staged_file.file_name().context("missing staged filename")?);
    let backup = suffixed_path(&target, if cfg!(windows) { ".old" } else { ".prev" });
    ensure!(
        staged != target && staged != backup,
        "staged executable aliases the target or its backup"
    );
    let staged_meta = staged.symlink_metadata()?;
    ensure!(
        staged_meta.is_file(),
        "staged executable must be a regular file"
    );
    validate_executable_magic(&staged)?;

    let existing = match target.symlink_metadata() {
        Ok(metadata) => {
            ensure!(metadata.is_file(), "update target must be a regular file");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    (staged_meta.dev(), staged_meta.ino()) != (metadata.dev(), metadata.ino()),
                    "staged executable is a hard link to the target"
                );
            }
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err).context("inspect update target"),
    };

    if staged.parent() == target.parent() {
        install_staged(&target, &staged, &backup, existing)
    } else {
        let temp = suffixed_path(&target, ".update.tmp");
        let mut copy = File::options()
            .write(true)
            .create_new(true)
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        let result = (|| {
            io::copy(&mut File::open(&staged)?, &mut copy)
                .context("copy update to the executable directory")?;
            drop(copy);
            validate_executable_magic(&temp)?;
            install_staged(&target, &temp, &backup, existing)
        })();
        if result.is_err() {
            remove_update_file(&temp);
        }
        result
    }
}

fn install_staged(target: &Path, stage: &Path, backup: &Path, existing: bool) -> Result<()> {
    let file = File::options()
        .write(true)
        .open(stage)
        .context("open staged executable for installation")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o755))
            .context("set executable permissions")?;
    }
    file.sync_all().context("sync staged executable")?;
    drop(file);

    if existing {
        match fs::remove_file(backup) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("remove stale executable backup"),
        }
        #[cfg(not(windows))]
        fs::hard_link(target, backup).context("create executable backup")?;
        #[cfg(windows)]
        fs::rename(target, backup).context("move executable to its backup")?;
    }
    if let Err(err) = fs::rename(stage, target) {
        #[cfg(windows)]
        if existing && let Err(restore) = fs::rename(backup, target) {
            bail!(
                "install executable failed ({err}); restore from {} also failed ({restore})",
                backup.display()
            );
        }
        return Err(err).context("install staged executable");
    }
    Ok(())
}

fn remove_update_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        log::warn!("could not remove {}: {err}", path.display());
    }
}

pub fn cleanup_stale_update_files(target_exe: &Path) {
    let _guard = UPDATE_FILES_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let Some(exe_name) = target_exe.file_name() else {
        return;
    };
    for suffix in [".update.tmp", ".prev", ".old"] {
        remove_update_file(&suffixed_path(target_exe, suffix));
    }
    let parent = match target_exe.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let prefix = [exe_name.as_encoded_bytes(), b".update."].concat();
    let suffix = b".tmp";
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|ft| !ft.is_dir()) {
                continue;
            }
            let file_name = entry.file_name();
            let bytes = file_name.as_encoded_bytes();
            if bytes.len() > prefix.len() + suffix.len()
                && bytes.starts_with(&prefix)
                && bytes.ends_with(suffix)
            {
                remove_update_file(&entry.path());
            }
        }
    }
}

// A small RFC 8259 reader. Only release fields are retained; unknown values still undergo
// syntax validation. The input and nesting limits bound memory and stack use.
mod json {
    use anyhow::{Context, Result, bail, ensure};

    const MAX_DEPTH: usize = 64;

    pub(super) struct Reader<'a> {
        input: &'a str,
        pos: usize,
    }

    impl<'a> Reader<'a> {
        pub(super) fn new(input: &'a str) -> Self {
            Self { input, pos: 0 }
        }

        fn peek(&self) -> Option<u8> {
            self.input.as_bytes().get(self.pos).copied()
        }

        fn whitespace(&mut self) {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                self.pos += 1;
            }
        }

        fn consume(&mut self, expected: u8) -> bool {
            if self.peek() == Some(expected) {
                self.pos += 1;
                true
            } else {
                false
            }
        }

        fn expect(&mut self, expected: u8) -> Result<()> {
            ensure!(
                self.consume(expected),
                "expected '{}' at JSON byte {}",
                char::from(expected),
                self.pos
            );
            Ok(())
        }

        fn literal(&mut self, value: &str) -> Result<()> {
            ensure!(
                self.input.as_bytes()[self.pos..].starts_with(value.as_bytes()),
                "invalid JSON literal at byte {}",
                self.pos
            );
            self.pos += value.len();
            Ok(())
        }

        pub(super) fn finish(mut self) -> Result<()> {
            self.whitespace();
            ensure!(
                self.pos == self.input.len(),
                "trailing JSON data at byte {}",
                self.pos
            );
            Ok(())
        }

        pub(super) fn object(
            &mut self,
            mut field: impl FnMut(&mut Self, &str) -> Result<()>,
        ) -> Result<()> {
            self.collection(b'{', b'}', |reader| {
                let key = reader.string()?;
                reader.whitespace();
                reader.expect(b':')?;
                field(reader, &key)
            })
        }

        pub(super) fn array(&mut self, element: impl FnMut(&mut Self) -> Result<()>) -> Result<()> {
            self.collection(b'[', b']', element)
        }

        fn collection(
            &mut self,
            open: u8,
            close: u8,
            mut entry: impl FnMut(&mut Self) -> Result<()>,
        ) -> Result<()> {
            self.whitespace();
            self.expect(open)?;
            self.whitespace();
            if self.consume(close) {
                return Ok(());
            }
            loop {
                entry(self)?;
                self.whitespace();
                if self.consume(close) {
                    return Ok(());
                }
                self.expect(b',')?;
            }
        }

        pub(super) fn optional_string(&mut self) -> Result<Option<String>> {
            self.whitespace();
            if self.peek() == Some(b'n') {
                self.literal("null")?;
                return Ok(None);
            }
            self.string().map(Some)
        }

        pub(super) fn string(&mut self) -> Result<String> {
            self.whitespace();
            self.expect(b'"')?;
            let mut value = String::new();
            let mut start = self.pos;
            while let Some(byte) = self.peek() {
                match byte {
                    b'"' => {
                        value.push_str(&self.input[start..self.pos]);
                        self.pos += 1;
                        return Ok(value);
                    }
                    b'\\' => {
                        value.push_str(&self.input[start..self.pos]);
                        self.pos += 1;
                        value.push(self.escape()?);
                        start = self.pos;
                    }
                    0..=31 => bail!("unescaped control character at JSON byte {}", self.pos),
                    _ => self.pos += 1,
                }
            }
            bail!("unterminated JSON string")
        }

        fn escape(&mut self) -> Result<char> {
            let byte = self.peek().context("truncated JSON escape")?;
            self.pos += 1;
            Ok(match byte {
                b'"' | b'\\' | b'/' => char::from(byte),
                b'b' => char::from(8),
                b'f' => char::from(12),
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let first = self.hex_quad()?;
                    let code = if (0xd800..=0xdbff).contains(&first) {
                        self.literal("\\u")?;
                        let second = self.hex_quad()?;
                        ensure!(
                            (0xdc00..=0xdfff).contains(&second),
                            "invalid JSON surrogate pair"
                        );
                        0x10000 + ((u32::from(first) - 0xd800) << 10) + u32::from(second) - 0xdc00
                    } else {
                        u32::from(first)
                    };
                    char::from_u32(code).context("invalid JSON Unicode code point")?
                }
                _ => bail!("invalid JSON escape"),
            })
        }

        fn hex_quad(&mut self) -> Result<u16> {
            let bytes = self
                .input
                .as_bytes()
                .get(self.pos..self.pos + 4)
                .context("truncated JSON Unicode escape")?;
            ensure!(
                bytes.iter().all(u8::is_ascii_hexdigit),
                "invalid JSON Unicode escape"
            );
            let hex = &self.input[self.pos..self.pos + 4];
            self.pos += 4;
            Ok(u16::from_str_radix(hex, 16)?)
        }

        fn digits(&mut self) -> Result<()> {
            let start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            ensure!(self.pos > start, "expected JSON digit at byte {}", self.pos);
            Ok(())
        }

        pub(super) fn number(&mut self) -> Result<&'a str> {
            self.whitespace();
            let start = self.pos;
            self.consume(b'-');
            if !self.consume(b'0') {
                self.digits()?;
            }
            if self.consume(b'.') {
                self.digits()?;
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                self.pos += 1;
                if !self.consume(b'+') {
                    self.consume(b'-');
                }
                self.digits()?;
            }
            Ok(&self.input[start..self.pos])
        }

        pub(super) fn skip_value(&mut self, depth: usize) -> Result<()> {
            ensure!(
                depth <= MAX_DEPTH,
                "JSON nesting exceeds {MAX_DEPTH} levels"
            );
            self.whitespace();
            match self.peek() {
                Some(b'{') => self.object(|reader, _| reader.skip_value(depth + 1)),
                Some(b'[') => self.array(|reader| reader.skip_value(depth + 1)),
                Some(b'"') => self.string().map(drop),
                Some(b't') => self.literal("true"),
                Some(b'f') => self.literal("false"),
                Some(b'n') => self.literal("null"),
                Some(b'-' | b'0'..=b'9') => self.number().map(drop),
                _ => bail!("invalid JSON value at byte {}", self.pos),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELEASE_JSON: &str = r#"{"tag_name":"v0.2.0","assets":[]}"#;
    #[cfg(unix)]
    const EXECUTABLE: &[u8] = b"\x7fELF test executable";
    #[cfg(windows)]
    const EXECUTABLE: &[u8] = b"MZ\x00\x00 test executable";

    #[test]
    fn curl_report_accepts_lf_and_crlf() {
        assert_eq!(
            curl_report(b"\nstreamdeck-http-status:000\n").unwrap(),
            (0, "")
        );

        let metadata = b"\r\nstreamdeck-http-status:200\r\n-----BEGIN CERTIFICATE-----\r\nexample\r\n-----END CERTIFICATE-----\r\n";
        let certs = "-----BEGIN CERTIFICATE-----\r\nexample\r\n-----END CERTIFICATE-----\r\n";
        assert_eq!(curl_report(metadata).unwrap(), (200, certs));
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "streamdeck-updater-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn file_url(path: &Path) -> String {
        let path = path.to_str().unwrap().replace('\\', "/");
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
                url.push_str(&hex_encode(&[b]));
            }
        }
        url
    }

    #[test]
    fn semver_precedence_and_validation() {
        let order = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "v1.0.0",
            "V2.0.0-1",
            "2.0.0-99999999999999999999999",
            "2.0.0--test",
        ];
        for pair in order.windows(2) {
            let earlier = SemVer::parse(pair[0]).unwrap();
            let later = SemVer::parse(pair[1]).unwrap();
            assert!(
                later.is_newer_than(&earlier),
                "{later} should follow {earlier}"
            );
        }
        let built = SemVer::parse("V2.5.0-pre.1+build.002").unwrap();
        assert_eq!(built, SemVer::parse("2.5.0-pre.1").unwrap());
        assert_eq!(built.to_string(), "2.5.0-pre.1");
        for bad in [
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.3-01",
            "1.2.3-",
            "1.2.3+",
            "1.2.3-a..b",
            "1.2.3-a_1",
            "1.2.3+b+c",
            "1.2.3\n",
            "18446744073709551616.0.0",
        ] {
            assert!(SemVer::parse(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn parses_github_release_json_and_escapes() {
        let release = parse_github_release_json(r#"
            {
                "tag_name":"V1.2.3-rc.2+abcdef",
                "name":"Deck \"Update\" \uD83D\ude80",
                "body":"line\n\r\t\b\f\\\/\u00e9",
                "html_url": null,
                "assets":[{"name":"streamdeck-client","browser_download_url":"https:\/\/example.com",
                            "size":18446744073709551615,"ignored":{"1":[false,null,-1.2E+30]}}],
                "unknown":[[],{"nested":{"tag_name":"not the release"}}]
            }
        "#).unwrap();
        assert_eq!(release.tag_name, "V1.2.3-rc.2+abcdef");
        assert_eq!(release.version.to_string(), "1.2.3-rc.2");
        assert_eq!(release.name.as_deref(), Some("Deck \"Update\" 🚀"));
        assert_eq!(release.body.as_deref(), Some("line\n\r\t\x08\x0c\\/é"));
        assert_eq!(release.html_url, None);
        assert_eq!(
            release.assets,
            [ReleaseAsset {
                name: "streamdeck-client".into(),
                browser_download_url: "https://example.com".into(),
                size: u64::MAX,
            }]
        );

        let lean = parse_github_release_json(RELEASE_JSON).unwrap();
        assert_eq!((lean.name, lean.body, lean.html_url), (None, None, None));
    }

    #[test]
    fn rejects_malformed_or_oversized_release_json() {
        for bad in [
            r#"[]"#,
            r#"{"tag_name":"v1.0.0"}"#,
            r#"{"assets":[]}"#,
            r#"{"tag_name":"nightly","assets":[]}"#,
            r#"{"tag_name":"1.0.0","assets":[{}]}"#,
            r#"{"tag_name":"1.0.0","assets":[],"body":false}"#,
            r#"{"tag_name":"1.0.0","assets":[],"name":null,"name":"a"}"#,
            r#"{"tag_name":"1.0.0","assets":[],"body":"\ud800"}"#,
            r#"{"tag_name":"1.0.0","assets":[],"body":"\udc00"}"#,
            r#"{"tag_name":"1.0.0","assets":[],"body":"\ud800\u0031"}"#,
            r#"{"tag_name":"1.0.0","assets":[],"body":"\u12é"}"#,
            r#"{"tag_name":"1.0.0","assets":[],"body":"\x01"}"#,
            r#"{"tag_name":"1.0.0","assets":[],}"#,
            r#"{"tag_name":"1.0.0","assets":[],"unknown":[1,]}"#,
            r#"{"tag_name":"1.0.0","assets":[],"unknown":01}"#,
            r#"{"tag_name":"1.0.0","assets":[],"unknown":1.}"#,
            r#"{"tag_name":"1.0.0","assets":[],"unknown":1e+}"#,
            r#"{"tag_name":"1.0.0","assets":[]}{}"#,
            r#"{"tag_name":"1.0.0","assets":[{"name":"client","browser_download_url":"https://example.com","size":-1}]}"#,
            r#"{"tag_name":"1.0.0","assets":[{"name":"client","browser_download_url":"https://example.com","size":1.5}]}"#,
        ] {
            assert!(parse_github_release_json(bad).is_err(), "accepted {bad:?}");
        }
        let deep = format!(
            r#"{{"tag_name":"1.0.0","assets":[],"unknown":{}null{}}}"#,
            "[".repeat(65),
            "]".repeat(65)
        );
        assert!(parse_github_release_json(&deep).is_err());
        let huge = " ".repeat(MAX_RELEASE_BYTES + 1) + RELEASE_JSON;
        assert!(parse_github_release_json(&huge).is_err());
        let control = RELEASE_JSON.replace("v0.2.0", "v0.2.0\t");
        assert!(parse_github_release_json(&control).is_err());
    }

    #[test]
    fn parses_checksums_and_prefers_targeted_executables() {
        let sha = "aB".repeat(32);
        let text = format!(
            "# release\r\n\r\n{sha}  client file\r\n{sha} *host\ninvalid  no\n{sha} unsupported\n"
        );
        assert_eq!(
            parse_checksums_file(&text),
            [
                (sha.to_lowercase(), "client file".into()),
                (sha.to_lowercase(), "host".into())
            ]
        );

        let mut release = parse_github_release_json(RELEASE_JSON).unwrap();
        release.assets = [
            "streamdeck-client",
            "streamdeck-client-windows-x86_64.exe",
            "streamdeck-client-linux-x86_64.sha256",
            "streamdeck-client-linux-x86_64.b3",
            "streamdeck-client-linux-x86_64.txt",
            "streamdeck-client-linux-x86_64.json",
            "streamdeck-client-linux-x86_64.tar.gz",
            "streamdeck-client-0.2.0-linux-x86_64",
            "streamdeck-client-linux-x86_64",
            "streamdeck-host-linux-aarch64.tar.gz",
            "streamdeck-desktop-linux-aarch64.zip",
            "SHA256SUMS",
            "BLAKE3SUMS",
        ]
        .into_iter()
        .map(|name| ReleaseAsset {
            name: name.into(),
            browser_download_url: String::new(),
            size: 1,
        })
        .collect();
        let find = |release: &ReleaseInfo, component, target| {
            select_asset_for(release, component, target).map(|asset| asset.name.clone())
        };
        use UpdateComponent::*;
        use UpdateTarget::*;
        assert_eq!(
            find(&release, Client, LinuxX86_64).as_deref(),
            Some("streamdeck-client-linux-x86_64")
        );
        release
            .assets
            .retain(|asset| asset.name != "streamdeck-client-linux-x86_64");
        assert_eq!(
            find(&release, Client, LinuxX86_64).as_deref(),
            Some("streamdeck-client-0.2.0-linux-x86_64")
        );
        assert_eq!(
            find(&release, Client, LinuxAarch64).as_deref(),
            Some("streamdeck-client")
        );
        assert_eq!(
            find(&release, Client, WindowsX86_64).as_deref(),
            Some("streamdeck-client-windows-x86_64.exe")
        );
        assert_eq!(
            find(&release, Host, LinuxAarch64).as_deref(),
            Some("streamdeck-host-linux-aarch64.tar.gz")
        );
        assert_eq!(find(&release, Desktop, LinuxAarch64), None);
        assert_eq!(
            select_checksum_asset(&release, &["blake3sums", "SHA256SUMS"])
                .unwrap()
                .name,
            "BLAKE3SUMS"
        );
        assert!(select_checksum_asset(&release, &["md5sums"]).is_none());
    }

    #[test]
    fn file_hashes_match_known_vectors_and_reject_tampering() {
        let dir = TempDir::new();
        let path = dir.file("test");
        fs::write(&path, b"abc").unwrap();
        let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let b3 = "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85";
        assert_eq!(hex_encode(&sha256_file(&path).unwrap()), sha);
        assert_eq!(hex_encode(&blake3_file(&path).unwrap()), b3);
        let hashes = [
            ExpectedHash::from_hex_sha256(&sha.to_uppercase()).unwrap(),
            ExpectedHash::from_hex_blake3(b3).unwrap(),
        ];
        for hash in hashes {
            hash.verify_file(&path).unwrap();
        }
        fs::write(&path, b"abd").unwrap();
        for hash in hashes {
            assert!(hash.verify_file(&path).is_err());
        }
        assert!(ExpectedHash::from_hex_sha256("abc").is_err());
        assert!(hex_decode("xy").is_err());
    }

    #[test]
    fn executable_magic_accepts_only_the_native_format() {
        let dir = TempDir::new();
        let path = dir.file("binary");
        fs::write(&path, EXECUTABLE).unwrap();
        validate_executable_magic(&path).unwrap();
        #[cfg(windows)]
        let other = b"\x7fELF";
        #[cfg(unix)]
        let other = b"MZ\0\0";
        for bytes in [&other[..], b"junk", b"MZ", b"", b"\x7fEL"] {
            fs::write(&path, bytes).unwrap();
            assert!(validate_executable_magic(&path).is_err());
        }
    }

    #[test]
    fn device_auth_checks_identity_time_window_and_key() {
        let key = [24; 32];
        let header = make_device_auth_header("deck-01", &key, 1000);
        let lookup = |id: &str| (id == "deck-01").then_some(key);
        assert!(header.starts_with("Device deck-01:1000:"));
        for now in [700, 1000, 1300] {
            assert_eq!(
                verify_device_auth_header(&header, now, lookup).as_deref(),
                Some("deck-01")
            );
        }
        assert!(verify_device_auth_header(&header, 1000, |_| Some([25; 32])).is_none());
        assert!(verify_device_auth_header(&header, 1000, |_| None).is_none());
        for now in [699, 1301, u64::MAX] {
            assert!(
                verify_device_auth_header(&header, now, |_| panic!("expired tag looked up a key"))
                    .is_none()
            );
        }
        for malformed in [
            header.replace("Device", "Bearer"),
            header.replace("deck-01", "other"),
            header.replace("1000", "01000"),
            format!("{header}:extra"),
        ] {
            assert!(verify_device_auth_header(&malformed, 1000, |_| Some(key)).is_none());
        }
    }

    #[test]
    fn fetches_local_override_and_enforces_url_and_text_limits() {
        let dir = TempDir::new();
        let path = dir.file("release notes.json");
        fs::write(&path, RELEASE_JSON).unwrap();
        let url = file_url(&path);
        assert_eq!(fetch_latest_release(Some(&url)).unwrap().tag_name, "v0.2.0");
        assert_eq!(
            fetch_text_url(&url, RELEASE_JSON.len(), &[], true, None).unwrap(),
            RELEASE_JSON
        );
        assert!(fetch_text_url(&url, RELEASE_JSON.len() - 1, &[], true, None).is_err());
        assert!(fetch_text_url(&url, MAX_RELEASE_BYTES, &[], false, None).is_err());
        assert!(fetch_text_url(&url, MAX_RELEASE_BYTES, &[], true, Some([0; 32])).is_err());
        fs::write(&path, [0xff]).unwrap();
        assert!(fetch_text_url(&url, MAX_RELEASE_BYTES, &[], true, None).is_err());

        for url in [
            "http://localhost:3000/u",
            "http://127.0.0.1/u",
            "http://[::1]/u",
        ] {
            assert!(classify_url(url, false).is_err());
            assert_eq!(classify_url(url, true).unwrap(), UrlKind::LoopbackHttp);
        }
        for url in [
            "http://localhost.evil.invalid/",
            "http://localhost@evil.invalid/",
            "http://127.0.0.2/",
            "http://localhost\\@evil.invalid/",
            "http://localhost%2f.evil.invalid/",
            "http://[::2]/",
            "file://other-host/path",
            "ftp://localhost/path",
            "https://localhost:42x/",
        ] {
            assert!(classify_url(url, true).is_err(), "accepted {url:?}");
        }
        assert_eq!(
            classify_url("https://100.64.1.10:8080/", false).unwrap(),
            UrlKind::Https { local: true }
        );
        assert_eq!(
            classify_url(DEFAULT_RELEASES_API, false).unwrap(),
            UrlKind::Https { local: false }
        );
    }

    #[test]
    fn downloads_verified_executables_and_cleans_up_failures() {
        let dir = TempDir::new();
        let source = dir.file("binary");
        let stage = dir.file("binary.update.tmp");
        fs::write(&source, EXECUTABLE).unwrap();
        let url = file_url(&source);
        let hashes = [
            ExpectedHash::Sha256(sha256_file(&source).unwrap()),
            ExpectedHash::Blake3(blake3_file(&source).unwrap()),
        ];
        for hash in hashes {
            download_verified_binary(&url, &stage, hash, &[], None).unwrap();
            assert_eq!(fs::read(&stage).unwrap(), EXECUTABLE);
            fs::remove_file(&stage).unwrap();
        }
        fs::write(&source, [EXECUTABLE, b"tampered"].concat()).unwrap();
        assert!(download_verified_binary(&url, &stage, hashes[0], &[], None).is_err());
        assert!(!stage.exists());
        fs::write(&source, b"not an executable").unwrap();
        let valid_hash = ExpectedHash::Blake3(blake3_file(&source).unwrap());
        assert!(download_verified_binary(&url, &stage, valid_hash, &[], None).is_err());
        assert!(!stage.exists());
        assert!(
            download_verified_binary("http://example.com", &stage, valid_hash, &[], None).is_err()
        );
        assert!(!stage.exists());
        fs::write(&stage, b"another update").unwrap();
        assert!(download_verified_binary(&url, &stage, valid_hash, &[], None).is_err());
        assert_eq!(fs::read(&stage).unwrap(), b"another update");
    }

    #[test]
    fn installs_from_same_and_different_directories_and_cleans_backups() {
        let dest_dir = TempDir::new();
        let source_dir = TempDir::new();
        let target = dest_dir.file("streamdeck-client");
        let staged = source_dir.file("client.update");
        let temp = suffixed_path(&target, ".update.tmp");
        let backup = suffixed_path(&target, if cfg!(windows) { ".old" } else { ".prev" });
        let previous = [EXECUTABLE, b" previous"].concat();
        fs::write(&target, &previous).unwrap();

        fs::write(&staged, b"garbage").unwrap();
        assert!(apply_binary_update(&target, &staged).is_err());
        assert_eq!(fs::read(&target).unwrap(), previous);
        assert!(!backup.exists());
        fs::write(&staged, EXECUTABLE).unwrap();
        apply_binary_update(&target, &staged).unwrap();
        assert_eq!(fs::read(&target).unwrap(), EXECUTABLE);
        assert_eq!(fs::read(&backup).unwrap(), previous);
        assert!(!temp.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                target.metadata().unwrap().permissions().mode() & 0o777,
                0o755
            );
        }

        fs::write(&temp, &previous).unwrap();
        assert!(apply_binary_update(&target, &staged).is_err());
        assert_eq!(fs::read(&temp).unwrap(), previous);
        apply_binary_update(&target, &temp).unwrap();
        assert_eq!(fs::read(&target).unwrap(), previous);
        assert_eq!(fs::read(&backup).unwrap(), EXECUTABLE);
        assert!(!temp.exists());

        fs::write(&temp, b"stale").unwrap();
        fs::write(
            suffixed_path(&target, if cfg!(windows) { ".prev" } else { ".old" }),
            b"stale",
        )
        .unwrap();
        cleanup_stale_update_files(&target);
        cleanup_stale_update_files(&target);
        for suffix in [".update.tmp", ".prev", ".old"] {
            assert!(!suffixed_path(&target, suffix).exists());
        }
        assert_eq!(fs::read(&target).unwrap(), previous);
    }

    #[test]
    fn cleanup_stale_update_files_removes_legacy_and_unique_stage_files() {
        let dir = TempDir::new();
        let target = dir.file("streamdeck-client");
        let legacy_stage = suffixed_path(&target, ".update.tmp");
        let unique_stage = suffixed_path(&target, ".update.12345.deadbeefcafebabe.tmp");
        let prev = suffixed_path(&target, ".prev");
        let old = suffixed_path(&target, ".old");
        let unrelated_log = suffixed_path(&target, ".log");
        let other_stage = dir.file("streamdeck-host.update.12345.deadbeefcafebabe.tmp");

        for path in [
            &target,
            &legacy_stage,
            &unique_stage,
            &prev,
            &old,
            &unrelated_log,
            &other_stage,
        ] {
            fs::write(path, b"data").unwrap();
        }

        cleanup_stale_update_files(&target);

        assert!(!legacy_stage.exists());
        assert!(!unique_stage.exists());
        assert!(!prev.exists());
        assert!(!old.exists());
        assert!(target.exists());
        assert!(unrelated_log.exists());
        assert!(other_stage.exists());
    }
}
