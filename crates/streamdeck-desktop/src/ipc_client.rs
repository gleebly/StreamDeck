//! Talking to the host over a Unix socket or authenticated Windows loopback TCP, with its files (`offline`) as a
//! fallback while the host is stopped. Both transports use one JSON request and response per connection.
//!
//! Everything the host answers is read into the typed views of `model`, which have no field for a secret, and the
//! answer is bounded (`MAX_RESPONSE`) and time-limited.

use crate::diagnostics::{self, DiagInput, DiagnosticsSummary};
use crate::model::{
    ConfigPatch, DEFAULT_UDP_PORT, DeviceKindParam, DeviceList, HostConfigView, HostState,
    RuntimeView, UpdateStatusView,
};
use crate::net::{self, LocalAddrs};
use crate::offline::{self, ConfigFiles};
use crate::qr;
use crate::service::{self, ServiceStatus};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
#[cfg(any(target_os = "windows", test))]
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The longest answer read from the host; a full `get_state` is a few KiB.
pub const MAX_RESPONSE: usize = 256 * 1024;
#[cfg(any(target_os = "windows", test))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Sending a request.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Waiting for the answer: the host gives its main loop up to 5 s (`REPLY_TIMEOUT` there) before answering itself.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest request the host takes (`MAX_JSON_LINE`).
const MAX_REQUEST: usize = 16_384;
#[cfg(any(target_os = "windows", test))]
const MAX_CONTROL_METADATA: u64 = 2048;
#[cfg(unix)]
const HOST_UPDATE_HINT: &str = "update it with scripts/host-install.sh";
#[cfg(target_os = "windows")]
const HOST_UPDATE_HINT: &str = "update it with the StreamDeck Windows Installer";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectTarget {
    Deck,
    Browser,
    All,
}

/// A request after `json `: the host's `JsonControlReq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostRequest {
    GetState {},
    #[cfg(any(target_os = "windows", test))]
    Shutdown {},
    UpdateConfig {
        patch: ConfigPatch,
    },
    CheckUpdate {},
    ApplyUpdate {},
    ListDevices {},
    RenameDevice {
        kind: DeviceKindParam,
        id: String,
        name: String,
    },
    RemoveDevice {
        kind: DeviceKindParam,
        id: String,
    },
    DisconnectSession {
        target: DisconnectTarget,
    },
    CancelPairing {
        kind: DeviceKindParam,
        peer_ip: String,
    },
}

#[derive(Debug)]
pub enum IpcError {
    /// No host listens on the socket: it is not running.
    Offline,
    /// A host listens but did not answer in JSON: one from before the desktop app.
    OldHost(String),
    /// The host answered `{"ok":false,"error":...}`.
    Host(String),
    Io(std::io::Error),
    Protocol(String),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline => write!(f, "the host is not running"),
            Self::OldHost(answer) => write!(
                f,
                "the running host is older than this app and does not understand it (it answered {answer:?}); \
                 {HOST_UPDATE_HINT}"
            ),
            Self::Host(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "talking to the host failed: {e}"),
            Self::Protocol(e) => write!(f, "the host's answer made no sense: {e}"),
        }
    }
}

impl std::error::Error for IpcError {}

/// `$XDG_RUNTIME_DIR/streamdeck-host.sock`, else `/tmp/streamdeck-host-<uid>.sock`, as the host.
#[cfg(unix)]
pub fn default_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("streamdeck-host.sock"),
        // SAFETY: getuid(2) takes no arguments, touches no memory of ours and cannot fail.
        None => PathBuf::from(format!("/tmp/streamdeck-host-{}.sock", unsafe {
            libc::getuid()
        })),
    }
}

/// The host's loopback port and token are published here while it runs.
#[cfg(target_os = "windows")]
pub fn default_socket_path() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir)
            .join("streamdeck")
            .join("host-control.json"),
        None => std::env::var_os("TEMP")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("streamdeck-host-control.json"),
    }
}

#[cfg(any(target_os = "windows", test))]
#[derive(Deserialize)]
struct ControlMetadata {
    port: u16,
    token: String,
}

#[cfg(any(target_os = "windows", test))]
impl ControlMetadata {
    fn read(path: &Path) -> Result<Self, IpcError> {
        let file = std::fs::File::open(path).map_err(connection_error)?;
        let mut bytes = Vec::new();
        file.take(MAX_CONTROL_METADATA + 1)
            .read_to_end(&mut bytes)
            .map_err(IpcError::Io)?;
        if bytes.len() as u64 > MAX_CONTROL_METADATA {
            return Err(IpcError::Protocol(
                "the control metadata file is too large".into(),
            ));
        }
        // Report malformed metadata without including any part of the token in the error.
        let data: Self = serde_json::from_slice(&bytes)
            .map_err(|_| IpcError::Protocol("invalid host control metadata".into()))?;
        if data.port == 0
            || data.token.len() != 64
            || !data
                .token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(IpcError::Protocol(
                "invalid host control port or token".into(),
            ));
        }
        Ok(data)
    }
}

#[derive(Debug, Clone)]
pub struct IpcClient {
    path: PathBuf,
}

impl IpcClient {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sends `request` and gives the answer's `data`.
    pub fn request(&self, request: &HostRequest) -> Result<serde_json::Value, IpcError> {
        let body = serde_json::to_string(request).map_err(|e| IpcError::Protocol(e.to_string()))?;
        if body.len() + 5 > MAX_REQUEST {
            return Err(IpcError::Protocol("the request is too long".into()));
        }
        self.send(&body)
    }

    #[cfg(unix)]
    fn send(&self, body: &str) -> Result<serde_json::Value, IpcError> {
        let stream = UnixStream::connect(&self.path).map_err(connection_error)?;
        stream
            .set_write_timeout(Some(WRITE_TIMEOUT))
            .map_err(IpcError::Io)?;
        stream
            .set_read_timeout(Some(READ_TIMEOUT))
            .map_err(IpcError::Io)?;
        exchange(&stream, &format!("json {body}\n"))
    }

    #[cfg(target_os = "windows")]
    fn send(&self, body: &str) -> Result<serde_json::Value, IpcError> {
        let metadata = ControlMetadata::read(&self.path)?;
        send_loopback_request(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, metadata.port),
            &metadata.token,
            body,
        )
    }
}

fn connection_error(e: std::io::Error) -> IpcError {
    match e.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => IpcError::Offline,
        _ => IpcError::Io(e),
    }
}

#[cfg(any(target_os = "windows", test))]
fn loopback_connect_error(e: std::io::Error) -> IpcError {
    match e.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::TimedOut => IpcError::Offline,
        _ => IpcError::Io(e),
    }
}

#[cfg(any(target_os = "windows", test))]
fn send_loopback_request(
    addr: SocketAddrV4,
    token: &str,
    body: &str,
) -> Result<serde_json::Value, IpcError> {
    let stream =
        TcpStream::connect_timeout(&addr.into(), CONNECT_TIMEOUT).map_err(loopback_connect_error)?;
    stream
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .map_err(IpcError::Io)?;
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(IpcError::Io)?;
    exchange(&stream, &format!("auth {token} json {body}\n"))
}

fn exchange(mut stream: impl Read + Write, request: &str) -> Result<serde_json::Value, IpcError> {
    stream.write_all(request.as_bytes()).map_err(IpcError::Io)?;
    parse_answer(&read_bounded_line(stream, READ_TIMEOUT)?)
}

/// One line of at most `MAX_RESPONSE` bytes, within `deadline` in all.
fn read_bounded_line<R: Read>(stream: R, deadline: Duration) -> Result<String, IpcError> {
    let started = Instant::now();
    let mut reader = BufReader::new(stream.take(MAX_RESPONSE as u64 + 1));
    let mut buf = Vec::with_capacity(4096);
    let timed_out = || {
        IpcError::Io(std::io::Error::new(
            ErrorKind::TimedOut,
            "the host did not answer in time",
        ))
    };
    loop {
        if started.elapsed() >= deadline {
            return Err(timed_out());
        }
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(timed_out());
            }
            Err(e) => return Err(IpcError::Io(e)),
        };
        if started.elapsed() >= deadline {
            return Err(timed_out());
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let len = newline.map_or(chunk.len(), |at| at + 1);
        buf.extend_from_slice(&chunk[..len]);
        reader.consume(len);
        if len == 0 || newline.is_some() || buf.len() > MAX_RESPONSE {
            break;
        }
    }
    if buf.len() > MAX_RESPONSE {
        return Err(IpcError::Protocol(format!(
            "the answer is longer than {} KiB",
            MAX_RESPONSE / 1024
        )));
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|_| IpcError::Protocol("the answer is not text".into()))
}

/// `{"ok":true,"data":...}` gives `data`; `{"ok":false,"error":...}` the host's error. A text answer (`err ...`) is
/// a host from before JSON requests.
pub fn parse_answer(line: &str) -> Result<serde_json::Value, IpcError> {
    let line = line.trim_end_matches('\r');
    if !line.starts_with('{') {
        let shown: String = line.chars().filter(|c| !c.is_control()).take(80).collect();
        return Err(IpcError::OldHost(shown));
    }
    #[derive(Deserialize)]
    struct Answer {
        ok: bool,
        #[serde(default)]
        data: serde_json::Value,
        #[serde(default)]
        error: Option<String>,
    }
    let answer: Answer =
        serde_json::from_str(line).map_err(|e| IpcError::Protocol(e.to_string()))?;
    if answer.ok {
        Ok(answer.data)
    } else {
        Err(IpcError::Host(
            answer
                .error
                .unwrap_or_else(|| "the host refused the request".into()),
        ))
    }
}

/// What a settings change did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UpdateOutcome {
    /// Saved while the host runs (else to host.conf for its next start).
    pub host_online: bool,
    /// Settings that wait for the host to restart.
    pub restart_required_fields: Vec<String>,
    /// Settings the host's command line overrides for this run.
    pub cli_overridden_fields: Vec<String>,
}

/// Features supported by this host platform so the UI hides controls that do not apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub browser_client: bool,
    pub virtual_display: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            browser_client: cfg!(target_os = "linux"),
            virtual_display: cfg!(target_os = "linux"),
        }
    }
}

/// Everything the window shows, gathered in one go.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AppSnapshot {
    pub host_online: bool,
    /// Why the host could not be asked, when a host runs but was no help.
    pub host_error: Option<String>,
    pub state: HostState,
    pub devices: DeviceList,
    pub devices_error: Option<String>,
    pub service: ServiceStatus,
    pub host_install_hint: &'static str,
    pub zerotier_endpoints: Vec<String>,
    pub vpn_interfaces: Vec<String>,
    pub capabilities: Capabilities,
    pub web_urls: Vec<String>,
    /// The QR code of `web_urls[0]`.
    pub qr_svg: Option<String>,
    pub diagnostics_summary: DiagnosticsSummary,
    pub socket_path: String,
    pub generated_at_unix: u64,
}

/// The host, by socket or by its files. Holds no state of its own, so each thread has its own copy.
#[derive(Debug, Clone)]
pub struct Backend {
    client: IpcClient,
    files: ConfigFiles,
    /// Whether a host process of this user runs (consulted before editing its files while it does not answer).
    host_running: fn() -> bool,
}

/// How the host answered a request that has an offline fallback.
enum Route<T> {
    Online(T),
    Offline,
}

impl Backend {
    pub fn from_env() -> Self {
        Self::new(
            IpcClient::new(default_socket_path()),
            ConfigFiles::from_env(),
        )
    }

    pub fn new(client: IpcClient, files: ConfigFiles) -> Self {
        Self {
            client,
            files,
            host_running: service::host_process_running,
        }
    }

    #[cfg(all(test, unix))]
    fn with_host_running(mut self, host_running: fn() -> bool) -> Self {
        self.host_running = host_running;
        self
    }

    /// The host's answer, or `Offline` when none runs. A host that answered but was no help is an error, and so is
    /// one that runs without answering: its files are not edited behind its back.
    fn ask(&self, request: &HostRequest) -> Result<Route<serde_json::Value>> {
        match self.client.request(request) {
            Ok(data) => Ok(Route::Online(data)),
            Err(IpcError::Offline) if (self.host_running)() => bail!(
                "the host is running but its control interface ({}) does not answer; restart the host and try again",
                self.client.path().display()
            ),
            Err(IpcError::Offline) => Ok(Route::Offline),
            Err(e) => Err(anyhow::Error::new(e)),
        }
    }

    pub fn update_config(&self, patch: &ConfigPatch) -> Result<UpdateOutcome> {
        if patch.is_empty() {
            bail!("nothing to change");
        }
        match self.ask(&HostRequest::UpdateConfig {
            patch: patch.clone(),
        })? {
            Route::Online(data) => {
                let fields = |key: &str| -> Vec<String> {
                    data.get(key)
                        .and_then(serde_json::Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .take(16)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                Ok(UpdateOutcome {
                    host_online: true,
                    restart_required_fields: fields("restart_required_fields"),
                    cli_overridden_fields: fields("cli_overridden_fields"),
                })
            }
            Route::Offline => {
                offline::update_host_conf(&self.files.host_conf(), patch)?;
                Ok(UpdateOutcome::default())
            }
        }
    }

    pub fn check_update(&self) -> Result<UpdateStatusView> {
        match self.ask(&HostRequest::CheckUpdate {})? {
            Route::Online(data) => {
                serde_json::from_value(data).context("reading the host's update status")
            }
            Route::Offline => Ok(offline::check_update_offline()),
        }
    }

    pub fn apply_update(&self) -> Result<serde_json::Value> {
        match self.ask(&HostRequest::ApplyUpdate {})? {
            Route::Online(data) => Ok(data),
            Route::Offline => bail!(
                "Start the StreamDeck host to apply the update, or download it from {}",
                offline::RELEASES_URL
            ),
        }
    }

    pub fn list_devices(&self) -> Result<DeviceList> {
        match self.ask(&HostRequest::ListDevices {})? {
            Route::Online(data) => {
                serde_json::from_value(data).context("reading the host's device list")
            }
            Route::Offline => self.saved_devices(),
        }
    }

    /// The paired devices as the host's files list them (reading is safe while a host runs; editing is not).
    fn saved_devices(&self) -> Result<DeviceList> {
        Ok(DeviceList {
            native: offline::list_native(&self.files.devices_json())?,
            browser: offline::list_browsers(&self.files.web_clients())?,
        })
    }

    /// True when the device was there to rename.
    pub fn rename_device(&self, kind: DeviceKindParam, id: &str, name: &str) -> Result<bool> {
        let name = offline::valid_device_name(name)?;
        let request = HostRequest::RenameDevice {
            kind,
            id: id.to_string(),
            name: name.clone(),
        };
        match self.ask(&request)? {
            Route::Online(data) => Ok(data
                .get("renamed")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)),
            Route::Offline => match kind {
                DeviceKindParam::Native => {
                    offline::rename_native(&self.files.devices_json(), id, &name)
                }
                DeviceKindParam::Browser => {
                    offline::rename_browser(&self.files.web_clients(), id, &name)
                }
            },
        }
    }

    /// True when the device was there to remove; its access ends at once (a session it runs is ended by the host).
    pub fn remove_device(&self, kind: DeviceKindParam, id: &str) -> Result<bool> {
        match self.ask(&HostRequest::RemoveDevice {
            kind,
            id: id.to_string(),
        })? {
            Route::Online(data) => Ok(data
                .get("removed")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)),
            Route::Offline => match kind {
                DeviceKindParam::Native => offline::remove_native(&self.files.devices_json(), id),
                DeviceKindParam::Browser => offline::remove_browser(&self.files.web_clients(), id),
            },
        }
    }

    pub fn disconnect_session(&self, target: DisconnectTarget) -> Result<serde_json::Value> {
        match self.ask(&HostRequest::DisconnectSession { target })? {
            Route::Online(data) => Ok(data),
            Route::Offline => bail!("the host is not running, so nothing is streaming"),
        }
    }

    pub fn cancel_pairing(&self, kind: DeviceKindParam, peer_ip: &str) -> Result<bool> {
        let ip: std::net::IpAddr = peer_ip.trim().parse().context("not an IP address")?;
        match self.ask(&HostRequest::CancelPairing {
            kind,
            peer_ip: ip.to_string(),
        })? {
            Route::Online(data) => Ok(data
                .get("cancelled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)),
            Route::Offline => bail!("the host is not running, so no pairing is waiting"),
        }
    }

    /// The host's state, from it or (offline) from its files. Never fails: what went wrong goes in the snapshot.
    pub fn snapshot(&self) -> AppSnapshot {
        let addrs = net::local_addrs();
        let service = service::status();
        self.snapshot_with(addrs, service)
    }

    fn offline_state(&self, addrs: &LocalAddrs) -> Result<HostState> {
        let config = offline::read_host_conf(&self.files.host_conf())?;
        Ok(offline_host_state(config, addrs))
    }

    pub(crate) fn snapshot_with(&self, addrs: LocalAddrs, service: ServiceStatus) -> AppSnapshot {
        let mut host_error = None;
        let mut host_online = false;
        let state = match self.client.request(&HostRequest::GetState {}) {
            Ok(data) => match serde_json::from_value::<HostState>(data) {
                Ok(state) => {
                    host_online = true;
                    state
                }
                Err(e) => {
                    host_online = true;
                    host_error = Some(format!("the host's state made no sense: {e}"));
                    self.offline_state(&addrs)
                        .unwrap_or_else(|_| offline_host_state(HostConfigView::default(), &addrs))
                }
            },
            Err(e) => {
                if !matches!(e, IpcError::Offline) {
                    host_online = !matches!(e, IpcError::Io(_));
                    host_error = Some(e.to_string());
                }
                match self.offline_state(&addrs) {
                    Ok(state) => state,
                    Err(read) => {
                        host_error.get_or_insert_with(|| format!("{read:#}"));
                        offline_host_state(HostConfigView::default(), &addrs)
                    }
                }
            }
        };
        // A host that runs but cannot be asked (one from before the desktop app, say) still has its files: they
        // are shown, read-only, rather than nothing.
        let listed = if host_error.is_some() {
            self.saved_devices()
        } else {
            self.list_devices()
        };
        let (devices, devices_error) = match listed {
            Ok(list) => (list, None),
            Err(e) => (DeviceList::default(), Some(format!("{e:#}"))),
        };
        let port = state
            .runtime
            .web_port
            .filter(|_| state.runtime.web_running)
            .unwrap_or(state.config.web_port);
        let web_urls = net::web_urls(&addrs, port);
        let qr_svg = web_urls.first().and_then(|url| qr::svg_for(url).ok());
        let zerotier_endpoints = addrs
            .zerotier_v4
            .iter()
            .copied()
            .map(std::net::IpAddr::from)
            .chain(
                addrs
                    .zerotier_v6
                    .iter()
                    .copied()
                    .map(std::net::IpAddr::from),
            )
            .map(|ip| std::net::SocketAddr::new(ip, state.udp_port).to_string())
            .collect();
        let vpn_interfaces = addrs.vpn_interfaces.clone();
        let input = DiagInput {
            host_online,
            host_version: state.version.clone(),
            host_error: host_error.clone(),
            service: service.clone(),
            #[cfg(unix)]
            web_port: port,
            udp_port: state.udp_port,
            addrs,
        };
        let diagnostics_summary = diagnostics::summarize(&diagnostics::quick_checks(&input));
        AppSnapshot {
            host_online,
            host_error,
            state,
            devices,
            devices_error,
            service,
            host_install_hint: service::NOT_INSTALLED,
            zerotier_endpoints,
            vpn_interfaces,
            capabilities: Capabilities::default(),
            web_urls,
            qr_svg,
            diagnostics_summary,
            socket_path: self.client.path().display().to_string(),
            generated_at_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }

    /// What the full diagnostics are about.
    pub fn diag_input(&self, snapshot: &AppSnapshot) -> DiagInput {
        DiagInput {
            host_online: snapshot.host_online,
            host_version: snapshot.state.version.clone(),
            host_error: snapshot.host_error.clone(),
            service: snapshot.service.clone(),
            #[cfg(unix)]
            web_port: snapshot
                .state
                .runtime
                .web_port
                .unwrap_or(snapshot.state.config.web_port),
            udp_port: snapshot.state.udp_port,
            addrs: net::local_addrs(),
        }
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn authenticates_and_parses_one_reply_then_reports_connection_refused() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let std::net::SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            panic!("expected an IPv4 listener");
        };
        let dir = crate::offline::tests::temp_dir("loopback");
        let path = dir.join("host-control.json");
        let token = "ab".repeat(32);
        let metadata = serde_json::json!({"port": addr.port(), "token": token, "pid": 321});
        std::fs::write(&path, metadata.to_string()).unwrap();
        let metadata = ControlMetadata::read(&path).unwrap();
        assert_eq!(metadata.port, addr.port());
        let request = serde_json::to_string(&HostRequest::Shutdown {}).unwrap();
        assert_eq!(request, r#"{"op":"shutdown"}"#);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert_eq!(line, format!("auth {token} json {{\"op\":\"shutdown\"}}\n"));
            stream
                .write_all(b"{\"ok\":true,\"data\":{\"stopping\":true}}\r\nignored\n")
                .unwrap();
        });
        let data = send_loopback_request(addr, &metadata.token, &request).unwrap();
        server.join().unwrap();
        assert_eq!(data, serde_json::json!({"stopping": true}));
        let result = send_loopback_request(addr, &metadata.token, &request);
        assert!(
            matches!(result, Err(IpcError::Offline)),
            "expected Offline, got {result:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_an_oversized_reply_and_does_not_include_bad_metadata_in_errors() {
        let bytes = vec![b'x'; MAX_RESPONSE + 1];
        assert!(matches!(
            read_bounded_line(bytes.as_slice(), READ_TIMEOUT),
            Err(IpcError::Protocol(_))
        ));
        let dir = crate::offline::tests::temp_dir("bad-control-metadata");
        let path = dir.join("host-control.json");
        let token = "AB".repeat(32);
        std::fs::write(
            &path,
            serde_json::json!({"port": 123, "token": token}).to_string(),
        )
        .unwrap();
        match ControlMetadata::read(&path) {
            Err(e @ IpcError::Protocol(_)) => assert!(!e.to_string().contains(&token)),
            _ => panic!("invalid token accepted"),
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The state shown while the host does not run: its saved settings, and this PC's own endpoints.
fn offline_host_state(config: HostConfigView, addrs: &LocalAddrs) -> HostState {
    HostState {
        effective_host_name: config
            .host_name
            .clone()
            .unwrap_or_else(net::system_host_name),
        host_name: config.host_name.clone(),
        version: None,
        uptime_secs: None,
        udp_port: DEFAULT_UDP_PORT,
        runtime: RuntimeView {
            endpoints: net::endpoints(addrs, DEFAULT_UDP_PORT),
            ..RuntimeView::default()
        },
        config,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::offline::tests::{HASH_1, KEY_A, KEY_B, devices_json, temp_dir};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    fn not_running() -> bool {
        false
    }

    fn running() -> bool {
        true
    }

    /// A stand-in host on a Unix socket: answers each connection's line with `answer(line)` and records the lines.
    struct MockHost {
        path: PathBuf,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl MockHost {
        fn start(dir: &Path, answer: fn(&str) -> String) -> Self {
            let path = dir.join("host.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&seen);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    let mut line = String::new();
                    if BufReader::new(&stream).read_line(&mut line).is_err() {
                        continue;
                    }
                    let line = line.trim_end().to_string();
                    let reply = answer(&line);
                    log.lock().unwrap().push(line);
                    let _ = (&stream).write_all(reply.as_bytes());
                }
            });
            Self { path, seen }
        }
    }

    fn files(dir: &Path) -> ConfigFiles {
        ConfigFiles {
            dir: dir.join("config"),
        }
    }

    fn host_answer(line: &str) -> String {
        let request: serde_json::Value =
            serde_json::from_str(line.strip_prefix("json ").unwrap()).unwrap();
        let data = match request["op"].as_str().unwrap() {
            "get_state" => serde_json::json!({
                "host_id": "0".repeat(32),
                "host_name": "Den PC",
                "effective_host_name": "Den PC",
                "version": "0.1.0",
                "uptime_secs": 42,
                "udp_port": 47998,
                "psk": "should never show",
                "config": {"web_enabled":true,"virtual_display":true,"virtual_size":[1280,800],"host_name":"Den PC",
                           "web_port":48000,"monitor":null,"codec":"hevc10","max_bitrate_kbps":120000,
                           "min_bitrate_kbps":2500,"audio_enabled":true,"input_enabled":true,"discoverable":true},
                "runtime": {"web_running":true,"web_port":48000,"endpoints":["192.168.5.13:47998"],
                            "monitors":["DP-1","HDMI-A-1"],"active_monitor":"DP-1","virtual_fallback_active":false,
                            "deck_session":{"device_id":"0123456789abcdef","device_name":"Deck","peer":"192.168.5.20:5000",
                                            "width":1280,"height":800,"fps":90,"codec":"hevc","started_at_unix":1,
                                            "bitrate_kbps":60000,"rtt_ms":3.5,"loss_pct":0.1},
                            "web_session":null,
                            "pending_pairings":[{"kind":"native","peer_ip":"192.168.5.21","code":"482917",
                                                 "expires_in_secs":272,"device_name":"New Deck","device_kind":"steam_deck"}]},
            }),
            "list_devices" => serde_json::json!({
                "native": [{"id":"0123456789abcdef","name":"Deck","kind":"steam_deck","key":KEY_A,
                            "paired_at":1,"last_seen_at":2,"last_addr":null,"connected":true}],
                "browser": [{"id":&HASH_1[..16],"hash":HASH_1,"name":"TV","paired_at":3,"connected":false}],
            }),
            "update_config" => {
                serde_json::json!({"state":{}, "restart_required_fields":["audio_enabled"],
                                                  "cli_overridden_fields":[]})
            }
            "rename_device" => serde_json::json!({"renamed": true}),
            "remove_device" => serde_json::json!({"removed": true, "disconnected": true}),
            "disconnect_session" => serde_json::json!({"deck": true, "browser": false}),
            "cancel_pairing" => serde_json::json!({"cancelled": true}),
            "check_update" => serde_json::json!({
                "current_version": "0.1.0",
                "latest_version": "0.2.0",
                "update_available": true,
                "state": "available"
            }),
            "apply_update" => serde_json::json!({"state": "applying"}),
            _ => return "{\"ok\":false,\"error\":\"bad request\"}\n".into(),
        };
        format!("{}\n", serde_json::json!({"ok": true, "data": data}))
    }

    fn snapshot_of(backend: &Backend) -> AppSnapshot {
        backend.snapshot_with(LocalAddrs::default(), ServiceStatus::default())
    }

    #[test]
    fn online_requests_speak_the_hosts_protocol() {
        let dir = temp_dir("ipc-online");
        let host = MockHost::start(&dir, host_answer);
        let backend =
            Backend::new(IpcClient::new(host.path.clone()), files(&dir)).with_host_running(running);

        let outcome = backend
            .update_config(&ConfigPatch {
                web_port: Some(48001),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome {
                host_online: true,
                restart_required_fields: vec!["audio_enabled".into()],
                cli_overridden_fields: vec![]
            }
        );
        assert!(
            backend
                .rename_device(DeviceKindParam::Native, "0123456789abcdef", " Den Deck ")
                .unwrap()
        );
        assert!(
            backend
                .remove_device(DeviceKindParam::Browser, &HASH_1[..16])
                .unwrap()
        );
        assert_eq!(
            backend.disconnect_session(DisconnectTarget::Deck).unwrap()["deck"],
            true
        );
        assert!(
            backend
                .cancel_pairing(DeviceKindParam::Native, " 192.168.5.21 ")
                .unwrap()
        );
        assert!(
            backend
                .cancel_pairing(DeviceKindParam::Native, "192.168.5.21; rm")
                .is_err(),
            "checked before sending"
        );
        assert!(
            backend
                .rename_device(DeviceKindParam::Native, "0123456789abcdef", "\u{7}")
                .is_err()
        );
        assert!(
            backend.update_config(&ConfigPatch::default()).is_err(),
            "an empty change is not sent"
        );

        let seen = host.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            [
                r#"json {"op":"update_config","patch":{"web_port":48001}}"#,
                r#"json {"op":"rename_device","kind":"native","id":"0123456789abcdef","name":"Den Deck"}"#,
                &format!(
                    r#"json {{"op":"remove_device","kind":"browser","id":"{}"}}"#,
                    &HASH_1[..16]
                ),
                r#"json {"op":"disconnect_session","target":"deck"}"#,
                r#"json {"op":"cancel_pairing","kind":"native","peer_ip":"192.168.5.21"}"#,
            ]
        );
        assert!(
            !dir.join("config").exists(),
            "online, the host's files are not touched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_online_snapshot_has_the_state_and_no_secrets() {
        let dir = temp_dir("ipc-snapshot");
        let host = MockHost::start(&dir, host_answer);
        let backend = Backend::new(IpcClient::new(host.path.clone()), files(&dir));
        let addrs = LocalAddrs {
            lan_v4: Some("192.168.5.13".parse().unwrap()),
            ..LocalAddrs::default()
        };
        let snap = backend.snapshot_with(addrs, ServiceStatus::default());
        assert!(snap.host_online);
        assert_eq!(snap.host_error, None);
        assert_eq!(snap.state.effective_host_name, "Den PC");
        assert_eq!(snap.state.runtime.monitors, ["DP-1", "HDMI-A-1"]);
        assert_eq!(snap.state.runtime.deck_session.as_ref().unwrap().fps, 90);
        assert_eq!(snap.state.runtime.pending_pairings[0].code, "482917");
        assert_eq!(snap.devices.native[0].name, "Deck");
        assert!(snap.devices.native[0].connected);
        assert_eq!(
            snap.web_urls,
            ["https://192.168.5.13:48000"],
            "the port the browser server runs on"
        );
        assert!(snap.qr_svg.as_deref().unwrap().starts_with("<svg"));
        let text = serde_json::to_string(&snap).unwrap();
        for secret in [
            KEY_A,
            HASH_1,
            "should never show",
            "\"key\"",
            "\"psk\"",
            "\"hash\"",
            "host_id",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_update_commands_round_trip_through_the_host_socket() {
        use crate::app::{UiRequest, dispatch};

        let dir = temp_dir("ipc-update");
        let host = MockHost::start(&dir, host_answer);
        let backend =
            Backend::new(IpcClient::new(host.path.clone()), files(&dir)).with_host_running(running);

        let status = dispatch(&backend, UiRequest::CheckUpdate {}).unwrap();
        assert_eq!(status["current_version"], "0.1.0");
        assert_eq!(status["latest_version"], "0.2.0");
        assert_eq!(status["update_available"], true);
        assert_eq!(status["state"], "available");
        assert_eq!(status["error"], serde_json::Value::Null);
        let applied = dispatch(&backend, UiRequest::ApplyUpdate {}).unwrap();
        assert_eq!(applied["state"], "applying");
        assert_eq!(
            *host.seen.lock().unwrap(),
            [
                r#"json {"op":"check_update"}"#,
                r#"json {"op":"apply_update"}"#
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn applying_offline_points_to_host_startup_and_manual_download() {
        let dir = temp_dir("ipc-update-offline");
        let backend = Backend::new(IpcClient::new(dir.join("absent.sock")), files(&dir))
            .with_host_running(not_running);
        let error = crate::app::dispatch(&backend, crate::app::UiRequest::ApplyUpdate {})
            .unwrap_err()
            .to_string();
        assert!(error.contains("Start the StreamDeck host"));
        assert!(error.contains(offline::RELEASES_URL));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_everything_comes_from_the_files() {
        let dir = temp_dir("ipc-offline");
        let config = files(&dir);
        std::fs::create_dir_all(&config.dir).unwrap();
        std::fs::write(
            config.host_conf(),
            "web=on\nvirtual_display=on\nvirtual_size=1280x800\nhost_name=Den\nweb_port=48100\n",
        )
        .unwrap();
        std::fs::write(config.devices_json(), devices_json()).unwrap();
        std::fs::write(
            config.web_clients(),
            format!("{HASH_1} 1700000000 Living room TV\n"),
        )
        .unwrap();
        // No host: the socket path does not exist.
        let backend = Backend::new(IpcClient::new(dir.join("absent.sock")), config.clone())
            .with_host_running(not_running);

        let addrs = LocalAddrs {
            lan_v4: Some("10.0.0.7".parse().unwrap()),
            ..LocalAddrs::default()
        };
        let snap = backend.snapshot_with(addrs, ServiceStatus::default());
        assert!(!snap.host_online);
        assert_eq!(snap.host_error, None);
        assert_eq!(
            (
                snap.state.effective_host_name.as_str(),
                snap.state.config.web_port
            ),
            ("Den", 48100)
        );
        assert_eq!(snap.state.runtime.endpoints, ["10.0.0.7:47998"]);
        assert_eq!(snap.web_urls, ["https://10.0.0.7:48100"]);
        assert!(snap.qr_svg.is_some());
        assert_eq!(snap.devices.native.len(), 2);
        assert_eq!(snap.devices.browser[0].name, "Living room TV");
        let text = serde_json::to_string(&snap).unwrap();
        for secret in [KEY_A, KEY_B, HASH_1, "\"key\""] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }

        let outcome = backend
            .update_config(&ConfigPatch {
                codec: Some("av1".into()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(outcome, UpdateOutcome::default());
        assert!(
            std::fs::read_to_string(config.host_conf())
                .unwrap()
                .contains("codec=av1\n")
        );
        assert!(
            backend
                .update_config(&ConfigPatch {
                    web_port: Some(1),
                    ..ConfigPatch::default()
                })
                .is_err()
        );

        assert!(
            backend
                .rename_device(DeviceKindParam::Native, "fedcba9876543210", "Work laptop")
                .unwrap()
        );
        assert!(
            backend
                .remove_device(DeviceKindParam::Native, "0123456789abcdef")
                .unwrap()
        );
        assert!(
            backend
                .rename_device(DeviceKindParam::Browser, &HASH_1[..16], "Kitchen TV")
                .unwrap()
        );
        let list = backend.list_devices().unwrap();
        assert_eq!(
            list.native
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["Work laptop"]
        );
        assert_eq!(list.browser[0].name, "Kitchen TV");
        let stored = std::fs::read_to_string(config.devices_json()).unwrap();
        assert!(stored.contains(KEY_B), "the remaining device keeps its key");
        assert!(
            !stored.contains("0123456789abcdef"),
            "the removed device is gone"
        );
        assert!(
            backend
                .remove_device(DeviceKindParam::Browser, &HASH_1[..16])
                .unwrap()
        );
        assert!(backend.list_devices().unwrap().browser.is_empty());

        assert!(backend.disconnect_session(DisconnectTarget::All).is_err());
        assert!(
            backend
                .cancel_pairing(DeviceKindParam::Browser, "192.168.5.30")
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_running_host_that_does_not_answer_keeps_its_files() {
        let dir = temp_dir("ipc-silent");
        let config = files(&dir);
        std::fs::create_dir_all(&config.dir).unwrap();
        std::fs::write(config.devices_json(), devices_json()).unwrap();
        // A stale socket file nobody listens on refuses connections.
        drop(UnixListener::bind(dir.join("stale.sock")).unwrap());
        let backend = Backend::new(IpcClient::new(dir.join("stale.sock")), config.clone())
            .with_host_running(running);
        assert!(
            backend
                .remove_device(DeviceKindParam::Native, "0123456789abcdef")
                .is_err()
        );
        assert!(
            backend
                .update_config(&ConfigPatch {
                    codec: Some("av1".into()),
                    ..ConfigPatch::default()
                })
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(config.devices_json()).unwrap(),
            devices_json()
        );
        assert!(!config.host_conf().exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_errors_old_hosts_and_bad_answers_are_reported() {
        let dir = temp_dir("ipc-errors");
        let refuse = MockHost::start(&dir, |_| {
            "{\"ok\":false,\"error\":\"a name has to be 1 to 48 characters\"}\n".into()
        });
        let client = IpcClient::new(refuse.path.clone());
        match client.request(&HostRequest::ListDevices {}) {
            Err(IpcError::Host(e)) => assert_eq!(e, "a name has to be 1 to 48 characters"),
            other => panic!("{other:?}"),
        }
        drop(refuse);
        std::fs::remove_file(dir.join("host.sock")).unwrap();

        let old = MockHost::start(&dir, |_| "err unknown command\n".into());
        let config = files(&dir);
        std::fs::create_dir_all(&config.dir).unwrap();
        std::fs::write(config.devices_json(), devices_json()).unwrap();
        let backend = Backend::new(IpcClient::new(old.path.clone()), config.clone())
            .with_host_running(running);
        let snap = snapshot_of(&backend);
        assert!(snap.host_online);
        assert!(
            snap.host_error
                .as_deref()
                .unwrap()
                .contains("older than this app"),
            "{:?}",
            snap.host_error
        );
        assert_eq!(
            (snap.devices.native.len(), snap.devices_error.as_deref()),
            (2, None),
            "the saved devices are shown read-only"
        );
        assert!(!serde_json::to_string(&snap).unwrap().contains(KEY_A));
        assert!(
            backend
                .remove_device(DeviceKindParam::Native, "0123456789abcdef")
                .is_err(),
            "no offline edits under a running host"
        );
        assert_eq!(
            std::fs::read_to_string(config.devices_json()).unwrap(),
            devices_json()
        );
        drop(old);
        std::fs::remove_file(dir.join("host.sock")).unwrap();

        let huge = MockHost::start(&dir, |_| {
            format!(
                "{{\"ok\":true,\"data\":\"{}\"}}\n",
                "x".repeat(MAX_RESPONSE + 10)
            )
        });
        match IpcClient::new(huge.path.clone()).request(&HostRequest::GetState {}) {
            Err(IpcError::Protocol(e)) => assert!(e.contains("longer than"), "{e}"),
            other => panic!("{other:?}"),
        }
        drop(huge);
        std::fs::remove_file(dir.join("host.sock")).unwrap();

        for (bad, want) in [
            ("{\"ok\":tru", "Protocol"),
            ("{\"data\":1}", "Protocol"),
            ("", "OldHost"),
        ] {
            let got = match parse_answer(bad) {
                Err(IpcError::Protocol(_)) => "Protocol",
                Err(IpcError::OldHost(_)) => "OldHost",
                other => panic!("{bad}: {other:?}"),
            };
            assert_eq!(got, want, "{bad}");
        }
        assert_eq!(
            parse_answer("{\"ok\":true,\"data\":{\"a\":1}}\r").unwrap()["a"],
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_that_never_answers_times_out() {
        let dir = temp_dir("ipc-timeout");
        let path = dir.join("slow.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let hold = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(READ_TIMEOUT + Duration::from_secs(1));
            drop(stream);
        });
        let started = Instant::now();
        match IpcClient::new(path).request(&HostRequest::GetState {}) {
            Err(IpcError::Io(e)) => assert_eq!(e.kind(), ErrorKind::TimedOut),
            other => panic!("{other:?}"),
        }
        assert!(started.elapsed() < READ_TIMEOUT + Duration::from_secs(1));
        hold.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requests_serialize_like_the_hosts_parser_expects() {
        let text = |r: HostRequest| serde_json::to_string(&r).unwrap();
        assert_eq!(text(HostRequest::GetState {}), r#"{"op":"get_state"}"#);
        assert_eq!(
            text(HostRequest::ListDevices {}),
            r#"{"op":"list_devices"}"#
        );
        assert_eq!(
            text(HostRequest::DisconnectSession {
                target: DisconnectTarget::All
            }),
            r#"{"op":"disconnect_session","target":"all"}"#
        );
        assert_eq!(
            text(HostRequest::UpdateConfig {
                patch: ConfigPatch {
                    virtual_size: Some((1920, 1080)),
                    ..ConfigPatch::default()
                }
            }),
            r#"{"op":"update_config","patch":{"virtual_size":[1920,1080]}}"#
        );
        let long = HostRequest::RenameDevice {
            kind: DeviceKindParam::Native,
            id: "x".into(),
            name: "n".repeat(MAX_REQUEST),
        };
        assert!(matches!(
            IpcClient::new(PathBuf::from("/nonexistent")).request(&long),
            Err(IpcError::Protocol(_))
        ));
        assert!(matches!(
            IpcClient::new(PathBuf::from("/nonexistent/x.sock")).request(&HostRequest::GetState {}),
            Err(IpcError::Offline)
        ));
    }
}
