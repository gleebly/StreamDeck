//! Browser client: open `https://<PC's address>:47990` on a TV (or anything with a browser) on the same network, and
//! the PC's screen plays there, with sound, over WebRTC.
//!
//! Controllers: a gamepad connected to the TV or the browser's computer works through the browser's Gamepad API, and
//! keyboard and mouse work too. Or the Deck keeps its own session and is the controller (and a second screen) while
//! the TV only watches: the two streams run side by side.
//!
//! HTTPS, with a certificate the host makes for itself, because browsers only give pages from secure origins the
//! Gamepad API. The browser warns about the certificate once. Plain HTTP on the same port is sent to HTTPS.
//! Only addresses on the local network, link-local, loopback and Tailscale are served.

mod auth;
mod h264;
mod protocol;
mod quality;
mod red;
pub mod rate;
mod session;
mod tls;

pub use auth::{BrowserDevice, Clients, PendingWebPairing};
pub use session::WebSource;

use crate::updater::{HostUpdater, cert_sha256};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use session::{StreamParams, WebSession};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streamdeck_proto::{
    PROTOCOL_VERSION,
    crypto::derive_key,
    updater::{hex_decode, hex_encode, verify_device_auth_header},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const DEFAULT_PORT: u16 = 47990;
/// UDP ports the browser stream's WebRTC traffic uses on the PC, so that a firewall can allow them.
pub const WEBRTC_UDP_PORTS: std::ops::RangeInclusive<u16> = 47991..=47995;

const INDEX_HTML: &str = include_str!("../../web/index.html");
const APP_JS: &str = include_str!("../../web/app.js");

const MAX_HEAD: usize = 16 * 1024;
/// An SDP answer is a few kilobytes.
const MAX_BODY: usize = 64 * 1024;
/// Connections open at once, in all and from one address. Each costs a file descriptor, and the process has 1024 for
/// everything, the Deck's stream included. A browser opens up to six to one host at once, and every request here has
/// its own connection: twice that leaves room for connections that are still closing.
const MAX_CONNECTIONS: usize = 32;
const MAX_CONNECTIONS_PER_PEER: usize = 12;
/// How long a browser has for the TLS handshake and its whole request. Every request is a single short one (there is
/// no streaming or long polling), so a connection still sending after this is holding a slot, not using it.
const CLIENT_DEADLINE: Duration = Duration::from_secs(15);
/// How long the PC may take over an answer, starting a stream being the slowest, and how long the browser then has to
/// take it.
const ANSWER_DEADLINE: Duration = Duration::from_secs(30);
const SEND_DEADLINE: Duration = Duration::from_secs(5);
const OTA_SEND_DEADLINE: Duration = Duration::from_secs(60);

pub struct DeviceKeys {
    devices_file: PathBuf,
    legacy_key: Option<[u8; 32]>,
}

impl DeviceKeys {
    pub fn new(devices_file: PathBuf, psk: &str) -> Self {
        let legacy_key = (!psk.is_empty()).then(|| {
            Self::decode_key(psk).unwrap_or_else(|| derive_key(psk, "streamdeck-ota-auth-v1"))
        });
        Self { devices_file, legacy_key }
    }

    fn decode_key(key: &str) -> Option<[u8; 32]> {
        hex_decode(key).ok()?.try_into().ok()
    }

    fn authorizes(&self, header: &str, now: u64) -> bool {
        let Some((id, _)) = header.strip_prefix("Device ").and_then(|fields| fields.split_once(':')) else {
            return false;
        };
        if id == "legacy" || id == "psk" {
            return verify_device_auth_header(header, now, |_| self.legacy_key).is_some();
        }
        // The store validates the file and gives native pairing and revocation immediate effect.
        if id.len() != 16 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        let devices = crate::devices::DeviceStore::load_from(self.devices_file.clone());
        devices.authenticate("", |key| {
            verify_device_auth_header(header, now, |_| Self::decode_key(key)).is_some()
        }).is_some_and(|auth| auth.device_id.as_deref() == Some(id))
    }
}

pub struct WebOptions {
    pub port: u16,
    /// Listen on loopback only (benchmarks).
    pub local_only: bool,
    pub source: WebSource,
    pub audio: bool,
    pub input: bool,
    /// Configured friendly host name (shared with the launcher); `None` falls back to the system hostname.
    pub host_name: Arc<Mutex<Option<String>>>,
    pub updater: Option<Arc<HostUpdater>>,
    pub device_keys: Option<Arc<DeviceKeys>>,
}

struct Server {
    tls: tokio_rustls::TlsAcceptor,
    cert_sha256: Option<[u8; 32]>,
    connections: Arc<ConnectionLimits>,
    pairing: Mutex<auth::Pairing>,
    code_file: Option<PathBuf>,
    clients: auth::Clients,
    session: Mutex<Option<WebSession>>,
    /// Who the browser stream in `session` is for. Locked after `session` where both are.
    session_info: Mutex<Option<ActiveWebSessionInfo>>,
    next_id: AtomicU64,
    opts: WebOptions,
}

/// The browser stream that runs, for the local control socket.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActiveWebSessionInfo {
    pub session_id: u64,
    /// The paired browser's id (the first 16 characters of `client_hash`).
    pub client_id: String,
    pub client_hash: String,
    pub client_name: String,
    pub peer: String,
    pub started_at_unix: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub kbps: u32,
    pub applied_kbps: u32,
    pub rtt_ms: f32,
    pub loss_pct: f32,
}

/// How long stopping the server waits for work already handed to blocking threads (a stream starting).
const STOP_DEADLINE: Duration = Duration::from_secs(5);

/// The running browser server. Dropping it ends the browser stream, if one runs, stops serving and frees the port
/// before it returns, so that a new server can bind it at once.
pub struct WebServer {
    server: Arc<Server>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WebServer {
    /// A browser stream is running (one whose browser left is not counted).
    pub fn is_streaming(&self) -> bool {
        self.server.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| !s.has_ended())
    }

    /// The browser stream that runs, and whose it is.
    pub fn active_session_info(&self) -> Option<ActiveWebSessionInfo> {
        let session = self.server.session.lock().unwrap_or_else(|e| e.into_inner());
        let active = session.as_ref().filter(|s| !s.has_ended())?;
        let id = active.id;
        let info = self.server.session_info.lock().unwrap_or_else(|e| e.into_inner());
        info.as_ref().filter(|i| i.session_id == id).cloned().map(|mut i| {
            i.kbps = active.live_kbps();
            (i.applied_kbps, i.rtt_ms, i.loss_pct) = active.live_telemetry();
            i
        })
    }

    /// Ends the browser stream, if one runs; true when there was one.
    pub fn disconnect_session(&self) -> bool {
        let taken = take_session_if(&self.server.session, |s| s.id, &self.server.session_info, |_| true);
        end_in_background(taken)
    }

    /// Ends the browser stream if it is for the browser `id_or_hash` (its whole hash or 16-character id): one that
    /// has just been unpaired. True when it was.
    pub fn disconnect_if_client(&self, id_or_hash: &str) -> bool {
        let taken = take_session_if(&self.server.session, |s| s.id, &self.server.session_info, |info| {
            auth::names_client(&info.client_hash, id_or_hash)
        });
        end_in_background(taken)
    }

    pub fn list_clients(&self) -> Vec<BrowserDevice> {
        self.server.clients.list_clients()
    }

    pub fn rename_client(&self, id_or_hash: &str, new_name: &str) -> Result<bool> {
        self.server.clients.rename_client(id_or_hash, new_name)
    }

    pub fn remove_client(&self, id_or_hash: &str) -> Result<bool> {
        self.server.clients.remove_client(id_or_hash)
    }

    /// The pairing codes waiting now. For the local control socket only: there is no HTTP route to them, as whoever
    /// reads a code could pair.
    pub fn pending_pairings(&self) -> Vec<PendingWebPairing> {
        self.server.pairing.lock().unwrap_or_else(|e| e.into_inner()).pending(Instant::now())
    }

    pub fn cancel_pairing(&self, ip: IpAddr) -> bool {
        let mut pairing = self
            .server
            .pairing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let canceled = pairing.cancel(ip);
        self.server
            .clear_expired_code_file(&pairing, Instant::now());
        canceled
    }

    pub fn port(&self) -> u16 {
        self.server.opts.port
    }

    pub fn ota_cert_sha256(&self) -> Option<[u8; 32]> {
        self.server.cert_sha256
    }
}

/// The session in `slot`, taken out, when `wanted` says so of the info `info` holds for it.
fn take_session_if<T>(
    slot: &Mutex<Option<T>>,
    id_of: impl Fn(&T) -> u64,
    info: &Mutex<Option<ActiveWebSessionInfo>>,
    wanted: impl Fn(&ActiveWebSessionInfo) -> bool,
) -> Option<T> {
    let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
    let id = id_of(slot.as_ref()?);
    let mut info = info.lock().unwrap_or_else(|e| e.into_inner());
    let matches = info.as_ref().is_some_and(|i| i.session_id == id && wanted(i));
    if !matches {
        return None;
    }
    *info = None;
    slot.take()
}

/// Stopping a stream waits for its thread and pipeline: that happens on a thread of its own, so the caller (the main
/// loop) does not wait. True when there was one to end.
fn end_in_background<T: Send + 'static>(session: Option<T>) -> bool {
    let Some(session) = session else { return false };
    if let Err(e) = std::thread::Builder::new().name("ds-web-end".into()).spawn(move || drop(session)) {
        // A failed spawn drops the closure, and the session in it, right here.
        log::warn!("Ended the browser stream on the calling thread ({e})");
    }
    true
}

/// `~/.config/streamdeck/web-clients`: the paired browsers, also while the browser server is off.
pub fn clients() -> Clients {
    Clients::new(config_dir().join("web-clients"))
}

impl Server {
    fn clear_expired_code_file(&self, pairing: &auth::Pairing, now: Instant) {
        if pairing.pending(now).is_empty() {
            clear_code_file(self.code_file.as_deref());
        }
    }

    fn attempt_pairing(&self, ip: IpAddr, code: &str, now: Instant) -> Result<(), auth::PairError> {
        let mut pairing = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let result = pairing.attempt(ip, code, now);
        if result.is_ok() {
            clear_code_file(self.code_file.as_deref());
        } else {
            self.clear_expired_code_file(&pairing, now);
        }
        result
    }
}

impl Drop for WebServer {
    fn drop(&mut self) {
        let take_session = |server: &Server| server.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        // The stream first, so that its capture and encoder stop while the server winds down.
        drop(take_session(&self.server));
        // A send fails only when the serving thread has already ended, which is what is wanted anyway.
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::error!("Browser server thread panicked");
        }
        // A request answered while the server was stopping may have started a stream after the first take.
        drop(take_session(&self.server));
        clear_code_file(self.server.code_file.as_deref());
    }
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".config")
        })
        .join("streamdeck")
}

/// Binds the port and serves browsers from a thread of its own.
pub fn start(opts: WebOptions) -> Result<WebServer> {
    start_in(opts, &config_dir())
}

/// `start`, with the certificate and the paired browsers kept in `dir`.
fn start_in(mut opts: WebOptions, dir: &std::path::Path) -> Result<WebServer> {
    let tls = tls::acceptor(dir)?;
    let listener = bind(opts.port, opts.local_only)?;
    opts.port = listener.local_addr()?.port();
    let server = Arc::new(Server {
        tls,
        cert_sha256: cert_sha256(dir),
        connections: Arc::new(ConnectionLimits::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_PEER)),
        pairing: Mutex::default(),
        code_file: std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join("streamdeck-web-code")),
        clients: auth::Clients::new(dir.join("web-clients")),
        session: Mutex::new(None),
        session_info: Mutex::new(None),
        next_id: AtomicU64::new(1),
        opts,
    });
    let serving = Arc::clone(&server);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("ds-web".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("Browser server: no runtime ({e})");
                    return;
                }
            };
            runtime.block_on(serve(serving, listener, stop_rx));
            // Ends the connections still open; a stream still starting on a blocking thread gets a little time.
            runtime.shutdown_timeout(STOP_DEADLINE);
        })
        .context("starting the browser server thread")?;
    Ok(WebServer { server, stop: Some(stop_tx), thread: Some(thread) })
}

fn bind(port: u16, local_only: bool) -> Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let (domain, addr): (Domain, SocketAddr) = if local_only {
        (Domain::IPV4, (Ipv4Addr::LOCALHOST, port).into())
    } else {
        (Domain::IPV6, (Ipv6Addr::UNSPECIFIED, port).into())
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    if !local_only {
        socket.set_only_v6(false)?;
    }
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into()).with_context(|| format!("TCP port {port} for the browser stream is taken"))?;
    socket.listen(64)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Serves until `stop` fires (or its sender is dropped), then lets go of the listening socket.
async fn serve(server: Arc<Server>, listener: std::net::TcpListener, mut stop: tokio::sync::oneshot::Receiver<()>) {
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            log::error!("Browser server: {e}");
            return;
        }
    };
    // A session whose browser left is cleaned up within a second, so that its capture and encoder stop.
    let reaping = Arc::clone(&server);
    let reaper = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            {
                let pairing = reaping.pairing.lock().unwrap_or_else(|e| e.into_inner());
                reaping.clear_expired_code_file(&pairing, Instant::now());
            }
            let ended = {
                let mut slot = reaping.session.lock().unwrap_or_else(|e| e.into_inner());
                if slot.as_ref().is_some_and(WebSession::has_ended) { slot.take() } else { None }
            };
            if let Some(ended) = ended {
                let _ = tokio::task::spawn_blocking(move || drop(ended)).await;
            }
        }
    });
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = &mut stop => break,
        };
        let (stream, peer) = match accepted {
            Ok(conn) => conn,
            Err(e) => {
                log::warn!("Browser server: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if !is_local_peer(peer.ip()) {
            log::warn!("Browser server: turned away {peer}, which is not on the local network");
            continue;
        }
        // Over the limit the connection is closed at once (dropping it), before it costs a task or a handshake.
        let Some(permit) = server.connections.try_acquire(peer.ip()) else {
            log::debug!("Browser server: turned away {peer}, too many connections");
            continue;
        };
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            serve_connection(server, stream, peer).await;
            drop(permit);
        });
    }
    reaper.abort();
    drop(listener);
    log::info!("Browser server stopped");
}

/// Caps connections open at once, in all and per address, so that a flood of them cannot use up the file descriptors
/// the rest of the host (the Deck's stream) needs.
struct ConnectionLimits {
    total: Arc<Semaphore>,
    per_peer: Mutex<HashMap<IpAddr, usize>>,
    per_peer_max: usize,
}

/// One open connection; dropping it frees its place.
struct ConnectionPermit {
    limits: Arc<ConnectionLimits>,
    ip: IpAddr,
    _total: OwnedSemaphorePermit,
}

impl ConnectionLimits {
    fn new(total: usize, per_peer: usize) -> Self {
        Self { total: Arc::new(Semaphore::new(total)), per_peer: Mutex::default(), per_peer_max: per_peer }
    }

    fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<ConnectionPermit> {
        let ip = ip.to_canonical();
        let mut per_peer = self.per_peer.lock().unwrap_or_else(|e| e.into_inner());
        if per_peer.get(&ip).is_some_and(|&n| n >= self.per_peer_max) {
            return None;
        }
        let total = Arc::clone(&self.total).try_acquire_owned().ok()?;
        *per_peer.entry(ip).or_insert(0) += 1;
        Some(ConnectionPermit { limits: Arc::clone(self), ip, _total: total })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut per_peer = self.limits.per_peer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = per_peer.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                per_peer.remove(&self.ip);
            }
        }
    }
}

/// Local network addresses, including peers on a local ZeroTier network.
pub(crate) fn is_local_peer(ip: IpAddr) -> bool {
    crate::network::is_private_peer(ip) || crate::network::is_ip_in_local_zerotier(ip)
}

async fn serve_connection(server: Arc<Server>, stream: TcpStream, peer: SocketAddr) {
    let _ = stream.set_nodelay(true);
    // One deadline for all the browser sends, so that a slow sender cannot stretch it step by step.
    let deadline = tokio::time::Instant::now() + CLIENT_DEADLINE;
    let mut first = [0u8; 1];
    match tokio::time::timeout_at(deadline, stream.peek(&mut first)).await {
        Ok(Ok(1)) => {}
        _ => return,
    }
    // 0x16 starts every TLS handshake; anything else is plain HTTP, which goes to HTTPS.
    if first[0] == 0x16 {
        let received = async {
            let mut tls = server.tls.accept(stream).await.ok()?;
            let request = read_request(&mut tls).await.ok()??;
            Some((tls, request))
        };
        let Ok(Some((tls, request))) = tokio::time::timeout_at(deadline, received).await else { return };
        answer(&server, tls, request, peer).await;
    } else {
        let _ = tokio::time::timeout_at(deadline, redirect_to_https(stream, server.opts.port)).await;
    }
}

struct Request {
    method: String,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    content_type: Option<String>,
    authorization: Option<String>,
    body: Vec<u8>,
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Option<Request>> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 48];
        let mut parsed = httparse::Request::new(&mut headers);
        let head_len = match parsed.parse(&buf)? {
            httparse::Status::Complete(len) => len,
            httparse::Status::Partial if buf.len() > MAX_HEAD => anyhow::bail!("request head too long"),
            httparse::Status::Partial => continue,
        };
        let header = |name: &str| {
            parsed
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(name))
                .and_then(|h| std::str::from_utf8(h.value).ok())
                .map(str::to_owned)
        };
        let length: usize = match header("content-length") {
            Some(v) => v.trim().parse().context("bad content-length")?,
            None => 0,
        };
        anyhow::ensure!(length <= MAX_BODY, "request body too long");
        let mut request = Request {
            method: parsed.method.unwrap_or("").to_string(),
            path: parsed.path.unwrap_or("/").to_string(),
            host: header("host"),
            origin: header("origin"),
            content_type: header("content-type"),
            authorization: header("authorization"),
            body: buf[head_len..].to_vec(),
        };
        while request.body.len() < length {
            let n = stream.read(&mut chunk).await?;
            anyhow::ensure!(n > 0, "request body cut short");
            request.body.extend_from_slice(&chunk[..n]);
        }
        request.body.truncate(length);
        return Ok(Some(request));
    }
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    location: Option<String>,
    download: Option<Download>,
}

struct Download {
    file: tokio::fs::File,
    size: u64,
    blake3: String,
}

impl Response {
    fn json(status: u16, value: serde_json::Value) -> Self {
        Self { status, content_type: "application/json", body: value.to_string().into_bytes(), location: None, download: None }
    }

    fn error(status: u16, message: impl std::fmt::Display) -> Self {
        Self::json(status, serde_json::json!({ "error": message.to_string() }))
    }

    fn head(&self) -> String {
        let reason = match self.status {
            200 => "OK",
            204 => "No Content",
            308 => "Permanent Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            409 => "Conflict",
            415 => "Unsupported Media Type",
            429 => "Too Many Requests",
            _ => "Error",
        };
        let length = self.download.as_ref().map_or(self.body.len() as u64, |download| download.size);
        let mut head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
             X-Frame-Options: DENY\r\nContent-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; \
             media-src 'self' blob:; frame-ancestors 'none'\r\n",
            self.status,
            self.content_type,
            length,
        );
        if let Some(location) = &self.location {
            head.push_str(&format!("Location: {location}\r\n"));
        }
        if let Some(download) = &self.download {
            head.push_str(&format!("X-StreamDeck-Blake3: {}\r\n", download.blake3));
        }
        head.push_str("\r\n");
        head
    }

    async fn send<S: AsyncWrite + Unpin>(self, mut stream: S) -> Result<()> {
        stream.write_all(self.head().as_bytes()).await?;
        if let Some(download) = self.download {
            let sent = tokio::io::copy(&mut download.file.take(download.size), &mut stream).await?;
            anyhow::ensure!(sent == download.size, "OTA client binary was truncated during transfer");
        } else {
            stream.write_all(&self.body).await?;
        }
        stream.shutdown().await?;
        Ok(())
    }
}

async fn redirect_to_https(mut stream: TcpStream, port: u16) -> Result<()> {
    let Some(request) = read_request(&mut stream).await? else { return Ok(()) };
    // The Host header comes from the browser, so only its address part is used, and only if it looks like one.
    let host = request
        .host
        .as_deref()
        .map(host_without_port)
        .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c)))
        .unwrap_or("localhost")
        .to_string();
    let response = Response {
        status: 308,
        content_type: "text/plain",
        body: b"StreamDeck needs https\n".to_vec(),
        location: Some(format!("https://{host}:{port}/")),
        download: None,
    };
    response.send(stream).await
}

/// `example:47990` -> `example`, `[fe80::1]:47990` -> `[fe80::1]`.
fn host_without_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.find(']').map_or(host, |end| &host[..=end]);
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    }
}

async fn answer<S: AsyncWrite + Unpin>(server: &Arc<Server>, stream: S, request: Request, peer: SocketAddr) {
    let Ok(response) = tokio::time::timeout(ANSWER_DEADLINE, route(server, request, peer)).await else { return };
    let deadline = if response.download.is_some() { OTA_SEND_DEADLINE } else { SEND_DEADLINE };
    let _ = tokio::time::timeout(deadline, response.send(stream)).await;
}

/// A page from any other site can make the browser send requests here too. Those whose `Origin` is not this page are
/// refused, and posts have to be JSON: a page from elsewhere can only send that after asking first (a CORS
/// preflight), which this server never answers, having no OPTIONS route, so the browser does not send the post at all.
fn refusal(request: &Request) -> Option<Response> {
    if let Some(origin) = request.origin.as_deref().map(str::trim) {
        let host = request.host.as_deref().map(str::trim).filter(|h| !h.is_empty());
        let ours =
            host.is_some_and(|host| origin.strip_prefix("https://").is_some_and(|o| o.eq_ignore_ascii_case(host)));
        if !ours {
            return Some(Response::error(403, "Requests from other sites are refused"));
        }
    }
    let json = request.content_type.as_deref().is_some_and(|t| {
        t.split(';').next().is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
    });
    if request.method == "POST" && !json {
        return Some(Response::error(415, "Requests have to be JSON"));
    }
    None
}

#[derive(Deserialize)]
struct PairBody {
    code: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct SessionBody {
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    /// Every H.264 `profile-level-id` the browser decodes, from `RTCRtpReceiver.getCapabilities`.
    #[serde(default)]
    h264_profiles: Vec<String>,
    /// The browser's codecs (`video/H264`, `audio/opus`, ...): for the log, and whether it takes RED for the sound.
    #[serde(default)]
    codecs: Vec<String>,
    /// The browser decodes AV1 smoothly and in hardware at the requested size (MediaCapabilities).
    #[serde(default)]
    av1: bool,
    #[serde(default = "yes")]
    audio: bool,
    #[serde(default = "yes")]
    input: bool,
}

impl SessionBody {
    /// At most 32 of each, in the shapes a browser writes them: these reach the log.
    fn is_valid(&self) -> bool {
        let profile = |p: &String| p.len() == 6 && p.bytes().all(|b| b.is_ascii_hexdigit());
        let codec = |c: &String| {
            (1..=32).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        };
        self.h264_profiles.len() <= 32
            && self.h264_profiles.iter().all(profile)
            && self.codecs.len() <= 32
            && self.codecs.iter().all(codec)
    }
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct AnswerBody {
    id: u64,
    sdp: String,
}

#[derive(Deserialize)]
struct StopBody {
    id: u64,
}

async fn route(server: &Arc<Server>, request: Request, peer: SocketAddr) -> Response {
    if let Some(refused) = refusal(&request) {
        log::debug!("Browser server: refused {} {} from {peer}", request.method, request.path);
        return refused;
    }
    let client = request.authorization.as_deref()
        .and_then(|header| header.strip_prefix("Bearer "))
        .and_then(|token| server.clients.identify(token.trim()));
    let paired = client.is_some();
    let path = request.path.split('?').next().unwrap_or("/");
    match (request.method.as_str(), path) {
        ("GET", "/" | "/index.html") => Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: INDEX_HTML.as_bytes().to_vec(),
            location: None,
            download: None,
        },
        ("GET", "/app.js") => Response {
            status: 200,
            content_type: "text/javascript; charset=utf-8",
            body: APP_JS.as_bytes().to_vec(),
            location: None,
            download: None,
        },
        ("GET", "/favicon.ico") => {
            Response { status: 204, content_type: "text/plain", body: Vec::new(), location: None, download: None }
        }
        ("GET", "/api/status") => {
            let host = server
                .opts
                .host_name
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(hostname);
            let update = server.opts.updater.as_ref().map(|updater| updater.release_status()).unwrap_or_default();
            Response::json(
                200,
                serde_json::json!({
                    "paired": paired,
                    "host": host,
                    "input": server.opts.input,
                    "audio": server.opts.audio,
                    "av1": session::can_send_av1(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "update_available": update.update_available,
                    "latest_version": update.latest_version,
                }),
            )
        }
        ("GET", "/api/update/manifest" | "/api/update/client") => {
            ota_response(server, request.authorization.as_deref(), path == "/api/update/client").await
        }
        ("POST", "/api/pair/request") => request_code(server, peer).await,
        ("POST", "/api/pair") => {
            let Ok(body) = serde_json::from_slice::<PairBody>(&request.body) else {
                return Response::error(400, "Bad request");
            };
            let result = server.attempt_pairing(peer.ip(), &body.code, Instant::now());
            match result {
                Ok(()) => match server.clients.add(&body.name) {
                    Ok(token) => {
                        let name = auth::clean_name(&body.name);
                        log::info!("Browser server: paired {peer} ({name})");
                        // So that a pairing nobody here asked for does not go unnoticed.
                        let body = format!("Paired the {name} at {}", peer.ip().to_canonical());
                        if let Err(e) = notify("StreamDeck pairing", &body).await {
                            log::warn!("Browser server: no desktop notification for the new pairing ({e})");
                        }
                        Response::json(200, serde_json::json!({ "token": token }))
                    }
                    Err(e) => {
                        log::error!("Browser server: could not store the pairing: {e:#}");
                        Response::error(500, "The PC could not store the pairing")
                    }
                },
                Err(e) => {
                    log::warn!("Browser server: {peer} failed to pair: {e}");
                    Response::error(if matches!(e, auth::PairError::Locked(_)) { 429 } else { 403 }, e)
                }
            }
        }
        ("POST", _) if path.starts_with("/api/session") && !paired => Response::error(401, "Not paired"),
        ("POST", "/api/session") => {
            let Ok(body) = serde_json::from_slice::<SessionBody>(&request.body) else {
                return Response::error(400, "Bad request");
            };
            if !body.is_valid() {
                return Response::error(400, "Bad request");
            }
            let Some((client_hash, client_name)) = client else { return Response::error(401, "Not paired") };
            start_session(server, body, peer, client_hash, client_name).await
        }
        ("POST", "/api/session/answer") => {
            let Ok(body) = serde_json::from_slice::<AnswerBody>(&request.body) else {
                return Response::error(400, "Bad request");
            };
            let server = Arc::clone(server);
            tokio::task::spawn_blocking(move || {
                let slot = server.session.lock().unwrap_or_else(|e| e.into_inner());
                match slot.as_ref().filter(|s| s.id == body.id) {
                    Some(session) => match session.accept_answer(&body.sdp) {
                        Ok(()) => Response::json(200, serde_json::json!({})),
                        Err(e) => {
                            // The details name the PC's devices and pipelines: the log has them, the browser not.
                            log::warn!("Browser stream {}: {e:#}", body.id);
                            Response::error(400, "The PC could not use the browser's answer")
                        }
                    },
                    None => Response::error(409, "That stream has ended"),
                }
            })
            .await
            .unwrap_or_else(|_| Response::error(500, "The PC failed"))
        }
        ("POST", "/api/session/stop") => {
            let Ok(body) = serde_json::from_slice::<StopBody>(&request.body) else {
                return Response::error(400, "Bad request");
            };
            let server = Arc::clone(server);
            let _ = tokio::task::spawn_blocking(move || {
                let ended = {
                    let mut slot = server.session.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.as_ref().is_some_and(|s| s.id == body.id) { slot.take() } else { None }
                };
                drop(ended);
            })
            .await;
            Response::json(200, serde_json::json!({}))
        }
        _ => Response::error(404, "Not found"),
    }
}

async fn ota_response(server: &Arc<Server>, header: Option<&str>, download: bool) -> Response {
    let (Some(header), Some(keys)) = (header, &server.opts.device_keys) else {
        return Response::error(401, "A valid Device authorization header is required");
    };
    let header = header.to_owned();
    let keys = Arc::clone(keys);
    let updater = server.opts.updater.clone();
    tokio::task::spawn_blocking(move || {
        if !keys.authorizes(&header, crate::now_unix()) {
            return Response::error(401, "A valid Device authorization header is required");
        }
        let client = updater.and_then(|updater| updater.open_ota_client());
        if !download {
            return Response::json(200, match client {
                Some((info, _)) => serde_json::json!({
                    "version": info.version,
                    "protocol": PROTOCOL_VERSION,
                    "size": info.size,
                    "blake3": hex_encode(&info.blake3),
                    "available": true,
                }),
                None => serde_json::json!({
                    "version": null,
                    "protocol": PROTOCOL_VERSION,
                    "size": 0,
                    "blake3": null,
                    "available": false,
                }),
            });
        }
        let Some((info, file)) = client else {
            return Response::error(404, "No client update binary is available");
        };
        log::debug!("Serving the LAN OTA binary from {}", info.path.display());
        Response {
            status: 200,
            content_type: "application/octet-stream",
            body: Vec::new(),
            location: None,
            download: Some(Download {
                file: tokio::fs::File::from_std(file),
                size: info.size,
                blake3: hex_encode(&info.blake3),
            }),
        }
    }).await.unwrap_or_else(|_| Response::error(500, "The PC failed"))
}

async fn request_code(server: &Arc<Server>, peer: SocketAddr) -> Response {
    let code = {
        let mut pairing = server.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let code = pairing.request(peer.ip(), now);
        if let Ok(auth::Requested {
            code,
            announce: true,
        }) = &code
        {
            announce_code(server.code_file.as_deref(), code, peer);
        } else {
            server.clear_expired_code_file(&pairing, now);
        }
        code
    };
    match code {
        Ok(auth::Requested { code, announce: true }) => {
            log::info!("Browser server: {peer} asks to pair; the code is shown on the PC");
            let body = format!(
                "Code for the browser at {}: {code}",
                peer.ip().to_canonical()
            );
            if notify("StreamDeck pairing", &body).await.is_err() {
                log::warn!("Browser server: no desktop notification for the pairing code");
            }
            Response::json(200, serde_json::json!({}))
        }
        // Shown a moment ago: once more would only be another notification over the game.
        Ok(auth::Requested { announce: false, .. }) => Response::json(200, serde_json::json!({})),
        Err(e) => {
            log::debug!("Browser server: {peer} asks to pair: {e}");
            Response::error(429, e)
        }
    }
}

/// Shows the code on the terminal and publishes it privately while the pairing lock is held.
fn announce_code(path: Option<&std::path::Path>, code: &str, peer: SocketAddr) {
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        eprintln!("Browser pairing code: {code}  (asked by {peer})");
    }
    if let Some(path) = path
        && let Err(err) = crate::devices::write_private_atomic(path, format!("{code}\n").as_bytes())
    {
        log::warn!("Browser server: could not write the pairing code file: {err:#}");
    }
}

fn clear_code_file(path: Option<&std::path::Path>) {
    if let Some(path) = path
        && let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("Browser server: could not remove the pairing code file: {err}");
    }
}

pub(crate) async fn notify(summary: &str, body: &str) -> Result<()> {
    // A notification daemon that hangs must not hold the browser's connection (and its place) for long.
    tokio::time::timeout(Duration::from_secs(5), notify_now(summary, body)).await.context("timed out")?
}

async fn notify_now(summary: &str, body: &str) -> Result<()> {
    use zbus::zvariant::Value;
    let conn = zbus::Connection::session().await?;
    let hints: HashMap<&str, Value> = HashMap::from([("urgency", Value::U8(2))]);
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &("StreamDeck", 0u32, "video-display", summary, body, Vec::<&str>::new(), hints, 120_000i32),
    )
    .await?;
    Ok(())
}

async fn start_session(
    server: &Arc<Server>,
    body: SessionBody,
    peer: SocketAddr,
    client_hash: String,
    client_name: String,
) -> Response {
    let av1 = body.av1 && session::can_send_av1();
    let params = StreamParams::bounded(
        body.width,
        body.height,
        body.fps,
        body.kbps,
        h264::choose(&body.h264_profiles),
        body.audio && server.opts.audio,
    );
    let params = StreamParams { av1, red: red::OFFER && red::listed(&body.codecs), ..params };
    let codecs = if body.codecs.is_empty() { "nothing it named".to_string() } else { body.codecs.join(" ") };
    let av1_note = match (body.av1, session::can_send_av1()) {
        (false, _) => "AV1 not in hardware",
        (true, true) => "AV1 in hardware",
        (true, false) => "AV1 in hardware, but this PC lacks rtpav1pay (gst-plugin-rsrtp)",
    };
    let codecs = format!("{codecs} (H.264 {}; {av1_note})", body.h264_profiles.join(" "));
    let input = body.input && server.opts.input;
    let server = Arc::clone(server);
    tokio::task::spawn_blocking(move || {
        let update_stream = match &server.opts.updater {
            Some(updater) => match updater.begin_stream() {
                Some(permit) => Some(permit),
                None => return Response::error(409, "The host is applying an update"),
            },
            None => None,
        };
        // One browser stream at a time: a new one (say, after a reload) replaces the old.
        let old = server.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(old);
        let id = server.next_id.fetch_add(1, Ordering::Relaxed);
        log::info!("Browser stream {id} for {peer}, which decodes {codecs}");
        match WebSession::start(id, &server.opts.source, params, input) {
            Ok((mut session, sdp)) => {
                session.update_stream = update_stream;
                let video = session.video.clone();
                let width = session.width;
                let height = session.height;
                let fps = session.fps;
                let kbps = session.live_kbps();
                let (applied_kbps, rtt_ms, loss_pct) = session.live_telemetry();
                let info = ActiveWebSessionInfo {
                    session_id: id,
                    client_id: client_hash.get(..16).unwrap_or(&client_hash).to_string(),
                    client_hash,
                    client_name,
                    peer: peer.to_string(),
                    started_at_unix: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs()),
                    width: u32::from(width),
                    height: u32::from(height),
                    fps: u32::from(fps),
                    codec: video.clone(),
                    kbps,
                    applied_kbps,
                    rtt_ms,
                    loss_pct,
                };
                let mut slot = server.session.lock().unwrap_or_else(|e| e.into_inner());
                *slot = Some(session);
                *server.session_info.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
                drop(slot);
                Response::json(
                    200,
                    serde_json::json!({
                        "id": id,
                        "sdp": sdp,
                        "video": video,
                        "width": width,
                        "height": height,
                        "fps": fps,
                        "kbps": kbps,
                    }),
                )
            }
            Err(e) => {
                log::error!("Browser stream {id} failed to start: {e:#}");
                Response::error(500, "The PC could not start the stream; its log says why")
            }
        }
    })
    .await
    .unwrap_or_else(|_| Response::error(500, "The PC failed"))
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "PC".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_requests_name_codecs_the_way_browsers_do() {
        let body = |extra: &str| {
            serde_json::from_str::<SessionBody>(&format!(
                r#"{{"width":1920,"height":1080,"fps":60,"kbps":20000{extra}}}"#
            ))
            .unwrap()
        };
        let plain = body("");
        assert!(plain.is_valid() && plain.h264_profiles.is_empty() && !plain.av1 && plain.audio && plain.input);
        assert!(body(r#","av1":true"#).av1);
        assert!(
            body(r#","h264_profiles":["42e01f","640C1f"],"codecs":["video/H264","audio/opus","video/rtx"]"#).is_valid()
        );
        for bad in [
            r#","h264_profiles":["42e01"]"#,
            r#","h264_profiles":["42e01g"]"#,
            r#","codecs":["video/H264\nforged log line"]"#,
            r#","codecs":[""]"#,
            r#","codecs":["video/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]"#,
        ] {
            assert!(!body(bad).is_valid(), "{bad}");
        }
        let many = format!(r#","codecs":[{}]"#, vec![r#""video/H264""#; 33].join(","));
        assert!(!body(&many).is_valid());
    }

    #[test]
    fn serves_only_the_local_network() {
        for ok in [
            "192.168.5.13",
            "10.0.0.2",
            "172.20.1.1",
            "127.0.0.1",
            "169.254.3.4",
            "100.101.102.103",
            "::1",
            "fe80::1",
            "fd7a:115c:a1e0::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_local_peer(ok.parse().unwrap()), "{ok}");
        }
        for no in ["8.8.8.8", "100.128.0.1", "2403:581b:8899::1", "::ffff:8.8.8.8"] {
            assert!(!is_local_peer(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn host_header_loses_its_port() {
        assert_eq!(host_without_port("192.168.5.13:47990"), "192.168.5.13");
        assert_eq!(host_without_port("192.168.5.13"), "192.168.5.13");
        assert_eq!(host_without_port("[fe80::1]:47990"), "[fe80::1]");
        assert_eq!(host_without_port("pc.local"), "pc.local");
    }

    #[tokio::test]
    async fn reads_a_request_with_body_and_token() {
        let raw =
            b"POST /api/pair HTTP/1.1\r\nHost: pc:47990\r\nAuthorization: Bearer abc\r\nContent-Length: 5\r\n\r\nhello";
        let mut reader: &[u8] = raw;
        let r = read_request(&mut reader).await.unwrap().unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/api/pair"));
        assert_eq!(r.authorization.as_deref(), Some("Bearer abc"));
        assert_eq!(r.host.as_deref(), Some("pc:47990"));
        assert_eq!(r.body, b"hello");
    }

    fn request(method: &str, host: Option<&str>, origin: Option<&str>, content_type: Option<&str>) -> Request {
        Request {
            method: method.to_string(),
            path: "/api/pair".to_string(),
            host: host.map(str::to_owned),
            origin: origin.map(str::to_owned),
            content_type: content_type.map(str::to_owned),
            authorization: None,
            body: Vec::new(),
        }
    }

    #[test]
    fn posts_have_to_be_json() {
        let host = Some("192.168.5.13:47990");
        for ok in ["application/json", "application/json; charset=utf-8", "Application/JSON"] {
            assert!(refusal(&request("POST", host, None, Some(ok))).is_none(), "{ok}");
        }
        for no in [None, Some("text/plain"), Some("application/x-www-form-urlencoded"), Some("multipart/form-data")] {
            assert_eq!(refusal(&request("POST", host, None, no)).map(|r| r.status), Some(415), "{no:?}");
        }
        assert!(refusal(&request("GET", host, None, None)).is_none(), "gets need none");
    }

    #[test]
    fn requests_from_other_sites_are_refused() {
        let json = Some("application/json");
        let ours = |host: &str, origin: &str| refusal(&request("POST", Some(host), Some(origin), json)).is_none();
        assert!(ours("192.168.5.13:47990", "https://192.168.5.13:47990"));
        assert!(ours("[fe80::1]:47990", "https://[fe80::1]:47990"));
        assert!(ours("PC.local:47990", "https://pc.local:47990"));
        assert!(!ours("192.168.5.13:47990", "https://evil.example"));
        assert!(!ours("192.168.5.13:47990", "http://192.168.5.13:47990"), "not over plain http");
        assert!(!ours("192.168.5.13:47990", "https://192.168.5.13:47991"));
        assert!(!ours("192.168.5.13:47990", "https://192.168.5.13:47990.evil.example"));
        assert!(!ours("192.168.5.13:47990", "null"));
        assert!(refusal(&request("POST", None, Some("https://192.168.5.13:47990"), json)).is_some(), "no host");
        assert!(refusal(&request("GET", Some("pc:47990"), Some("https://evil.example"), None)).is_some());
        assert!(refusal(&request("GET", Some("pc:47990"), None, None)).is_none(), "no origin: a page load");
    }

    #[tokio::test]
    async fn reads_origin_and_content_type() {
        let raw = b"POST /api/pair HTTP/1.1\r\nHost: pc:47990\r\nOrigin: https://pc:47990\r\n\
                    Content-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let mut reader: &[u8] = raw;
        let r = read_request(&mut reader).await.unwrap().unwrap();
        assert_eq!(r.origin.as_deref(), Some("https://pc:47990"));
        assert_eq!(r.content_type.as_deref(), Some("application/json"));
        assert!(refusal(&r).is_none());
    }

    #[test]
    fn connections_are_capped_in_all_and_per_address() {
        let limits = Arc::new(ConnectionLimits::new(4, 2));
        let a: IpAddr = "192.168.5.20".parse().unwrap();
        let b: IpAddr = "192.168.5.21".parse().unwrap();
        let a1 = limits.try_acquire(a).unwrap();
        let a2 = limits.try_acquire("::ffff:192.168.5.20".parse().unwrap()).unwrap();
        assert!(limits.try_acquire(a).is_none(), "two per address");
        let b1 = limits.try_acquire(b).unwrap();
        let b2 = limits.try_acquire(b).unwrap();
        let c: IpAddr = "192.168.5.22".parse().unwrap();
        assert!(limits.try_acquire(c).is_none(), "four in all");
        assert!(!limits.per_peer.lock().unwrap().contains_key(&c), "a refusal leaves nothing behind");
        drop(a1);
        assert!(limits.try_acquire(b).is_none(), "b still has its two");
        let c1 = limits.try_acquire(c).unwrap();
        drop((a2, b1, b2, c1));
        assert!(limits.per_peer.lock().unwrap().is_empty());
        assert_eq!(limits.total.available_permits(), 4);
    }

    #[tokio::test]
    async fn refuses_oversized_bodies() {
        let raw = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        let mut reader: &[u8] = raw.as_bytes();
        assert!(read_request(&mut reader).await.is_err());
    }

    #[test]
    fn start_stop_and_restart_releases_the_port() {
        let dir = std::env::temp_dir().join(format!("streamdeck-web-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let opts = || WebOptions {
            port,
            local_only: true,
            source: WebSource::Fixed(crate::video::VideoSource::TestPattern),
            audio: false,
            input: false,
            host_name: Arc::default(),
            updater: None,
            device_keys: None,
        };
        let first = start_in(opts(), &dir).unwrap();
        // It is serving: plain HTTP is sent on to HTTPS.
        let mut conn = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        std::io::Write::write_all(&mut conn, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut reply = [0u8; 12];
        std::io::Read::read_exact(&mut conn, &mut reply).unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 30"), "{:?}", String::from_utf8_lossy(&reply));

        let stopping = Instant::now();
        drop(first);
        assert!(stopping.elapsed() < STOP_DEADLINE, "stopping took {:?}", stopping.elapsed());
        // The port is free the moment the drop returns: nobody listens there any more ...
        assert!(std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
        // ... and a second server takes it at once.
        let second = start_in(opts(), &dir).unwrap();
        assert!(std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok());
        drop(second);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn info(session_id: u64, hash: &str) -> ActiveWebSessionInfo {
        ActiveWebSessionInfo {
            session_id,
            client_id: hash[..16].to_string(),
            client_hash: hash.to_string(),
            client_name: "TV".into(),
            peer: "192.168.5.30:50000".into(),
            started_at_unix: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "H.264".into(),
            kbps: 20_000,
            applied_kbps: 19_000,
            rtt_ms: 4.2,
            loss_pct: 0.5,
        }
    }

    #[test]
    fn only_the_named_browsers_stream_is_ended() {
        let hash = "ab".repeat(32);
        let other = "cd".repeat(32);
        // A stand-in for a running stream: its id.
        let slot = Mutex::new(Some(7u64));
        let meta = Mutex::new(Some(info(7, &hash)));
        let id = |s: &u64| *s;
        assert_eq!(take_session_if(&slot, id, &meta, |i| auth::names_client(&i.client_hash, &other)), None);
        assert_eq!(take_session_if(&slot, id, &meta, |i| auth::names_client(&i.client_hash, &other[..16])), None);
        assert_eq!(take_session_if(&slot, id, &meta, |i| auth::names_client(&i.client_hash, "ab")), None, "too short");
        assert_eq!(*slot.lock().unwrap(), Some(7), "still running");
        assert_eq!(take_session_if(&slot, id, &meta, |i| auth::names_client(&i.client_hash, &hash[..16])), Some(7));
        assert_eq!((*slot.lock().unwrap(), meta.lock().unwrap().clone()), (None, None), "ended, info gone");

        // By the whole hash too.
        let slot = Mutex::new(Some(8u64));
        let meta = Mutex::new(Some(info(8, &hash)));
        assert_eq!(take_session_if(&slot, id, &meta, |i| auth::names_client(&i.client_hash, &hash.to_uppercase())), Some(8));

        // Info left from an earlier stream does not end a newer one.
        let slot = Mutex::new(Some(9u64));
        let meta = Mutex::new(Some(info(8, &hash)));
        assert_eq!(take_session_if(&slot, id, &meta, |_| true), None);
        assert!(end_in_background(Some(5u64)));
        assert!(!end_in_background(None::<u64>));
    }

    #[test]
    fn active_session_info_serializes_for_the_control_socket() {
        let json = serde_json::to_value(info(3, &"ef".repeat(32))).unwrap();
        assert_eq!(json["client_id"], "efefefefefefefef");
        assert_eq!((json["width"].as_u64(), json["codec"].as_str()), (Some(1920), Some("H.264")));
        assert_eq!(json["applied_kbps"], 19_000);
        assert_eq!(json["rtt_ms"], serde_json::json!(4.2_f32));
        assert_eq!(json["loss_pct"], 0.5);
    }

    #[test]
    fn pairing_code_file_is_private_and_removed_on_consumption_expiry_cancel_and_shutdown() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("streamdeck-web-code-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("streamdeck-web-code");
        let server = Arc::new(Server {
            tls: tls::acceptor(&dir).unwrap(),
            cert_sha256: None,
            connections: Arc::new(ConnectionLimits::new(
                MAX_CONNECTIONS,
                MAX_CONNECTIONS_PER_PEER,
            )),
            pairing: Mutex::default(),
            code_file: Some(path.clone()),
            clients: auth::Clients::new(dir.join("web-clients")),
            session: Mutex::new(None),
            session_info: Mutex::new(None),
            next_id: AtomicU64::new(1),
            opts: WebOptions {
                port: 0,
                local_only: true,
                source: WebSource::Fixed(crate::video::VideoSource::TestPattern),
                audio: false,
                input: false,
                host_name: Arc::default(),
                updater: None,
                device_keys: None,
            },
        });
        let web = WebServer {
            server: Arc::clone(&server),
            stop: None,
            thread: None,
        };
        let peer: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let now = Instant::now();
        let publish = |now| {
            let code = server
                .pairing
                .lock()
                .unwrap()
                .request(peer.ip(), now)
                .unwrap()
                .code;
            announce_code(Some(&path), &code, peer);
            code
        };

        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let code = publish(now);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{code}\n"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        server.attempt_pairing(peer.ip(), &code, now).unwrap();
        assert!(!path.exists());

        let later = now + Duration::from_secs(300);
        publish(later);
        let pairing = server.pairing.lock().unwrap();
        server.clear_expired_code_file(&pairing, later);
        assert!(path.exists());
        server.clear_expired_code_file(&pairing, later + Duration::from_secs(300));
        assert!(!path.exists());
        drop(pairing);

        publish(later + Duration::from_secs(300));
        assert!(web.cancel_pairing(peer.ip()));
        assert!(!path.exists());

        publish(later + Duration::from_secs(600));
        drop(web);
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn pending_pairings_and_devices_are_not_served_over_http() {
        let dir = std::env::temp_dir().join(format!("streamdeck-web-routes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let server = Arc::new(Server {
            tls: tls::acceptor(&dir).unwrap(),
            cert_sha256: cert_sha256(&dir),
            connections: Arc::new(ConnectionLimits::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_PEER)),
            pairing: Mutex::default(),
            code_file: None,
            clients: auth::Clients::new(dir.join("web-clients")),
            session: Mutex::new(None),
            session_info: Mutex::new(None),
            next_id: AtomicU64::new(1),
            opts: WebOptions {
                port: 0,
                local_only: true,
                source: WebSource::Fixed(crate::video::VideoSource::TestPattern),
                audio: false,
                input: false,
                host_name: Arc::default(),
                updater: None,
                device_keys: None,
            },
        });
        let peer: SocketAddr = "192.168.5.30:50000".parse().unwrap();
        // A code is waiting, so a route that showed it would have something to show.
        let code = server.pairing.lock().unwrap().request(peer.ip(), Instant::now()).unwrap().code;
        for (method, path) in [
            ("GET", "/api/pair/pending"),
            ("GET", "/api/pairings"),
            ("GET", "/api/pending"),
            ("GET", "/api/devices"),
            ("GET", "/api/clients"),
            ("POST", "/api/pair/cancel"),
            ("POST", "/api/devices/remove"),
        ] {
            let mut r = request(method, Some("pc:47990"), None, Some("application/json"));
            r.path = path.to_string();
            let response = route(&server, r, peer).await;
            assert_eq!(response.status, 404, "{method} {path}");
            assert!(!String::from_utf8_lossy(&response.body).contains(&code), "{method} {path}");
        }
        let mut status = request("GET", Some("pc:47990"), None, None);
        status.path = "/api/status".into();
        let body = String::from_utf8(route(&server, status, peer).await.body).unwrap();
        assert!(!body.contains(&code), "{body}");
        let status: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(status["update_available"], false);
        assert!(status.get("latest_version").unwrap().is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn status_reports_configured_host_name_live() {
        let dir = std::env::temp_dir().join(format!("streamdeck-web-hostname-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host_name = Arc::new(Mutex::new(None));
        let server = Arc::new(Server {
            tls: tls::acceptor(&dir).unwrap(),
            cert_sha256: cert_sha256(&dir),
            connections: Arc::new(ConnectionLimits::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_PEER)),
            pairing: Mutex::default(),
            code_file: None,
            clients: auth::Clients::new(dir.join("web-clients")),
            session: Mutex::new(None),
            session_info: Mutex::new(None),
            next_id: AtomicU64::new(1),
            opts: WebOptions {
                port: 0,
                local_only: true,
                source: WebSource::Fixed(crate::video::VideoSource::TestPattern),
                audio: false,
                input: false,
                host_name: Arc::clone(&host_name),
                updater: None,
                device_keys: None,
            },
        });
        let peer: SocketAddr = "192.168.5.30:50000".parse().unwrap();
        let fetch_host = || {
            let server = Arc::clone(&server);
            async move {
                let mut status = request("GET", Some("pc:47990"), None, None);
                status.path = "/api/status".into();
                let resp = route(&server, status, peer).await;
                assert_eq!(resp.status, 200);
                let json: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
                json["host"].as_str().unwrap().to_string()
            }
        };

        let fallback = hostname();
        assert_eq!(fetch_host().await, fallback);
        *host_name.lock().unwrap() = Some("Living Room PC".into());
        assert_eq!(fetch_host().await, "Living Room PC");
        *host_name.lock().unwrap() = Some("   ".into());
        assert_eq!(fetch_host().await, fallback);
        *host_name.lock().unwrap() = None;
        assert_eq!(fetch_host().await, fallback);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn status_reflects_a_checked_release_and_ota_routes_require_the_paired_key() {
        use crate::devices::{DeviceKind, DeviceStore};
        use streamdeck_proto::updater::make_device_auth_header;

        let dir = std::env::temp_dir().join(format!("streamdeck-web-ota-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("updates")).unwrap();
        let release = dir.join("release.json");
        std::fs::write(&release, r#"{"tag_name":"v99.0.0","assets":[]}"#).unwrap();
        let binary = b"\x7fELF update test";
        let path = dir.join("updates/streamdeck-client");
        std::fs::write(&path, binary).unwrap();
        std::fs::write(path.with_extension("version"), "99.0.0").unwrap();
        let updater = Arc::new(HostUpdater::test_at(&dir, Some(&release)));
        let devices_file = dir.join("devices.json");
        let mut devices = DeviceStore::load_from(devices_file.clone());
        let (deck, key) = devices.add_device("Deck", DeviceKind::SteamDeck, None).unwrap();
        let (other, _) = devices.add_device("Other", DeviceKind::SteamDeck, None).unwrap();
        let key = DeviceKeys::decode_key(&key).unwrap();
        let psk = "test legacy PSK";
        let web = start_in(WebOptions {
            port: 0,
            local_only: true,
            source: WebSource::Fixed(crate::video::VideoSource::TestPattern),
            audio: false,
            input: false,
            host_name: Arc::default(),
            updater: Some(Arc::clone(&updater)),
            device_keys: Some(Arc::new(DeviceKeys::new(devices_file, psk))),
        }, &dir).unwrap();
        let peer: SocketAddr = "192.168.5.30:50000".parse().unwrap();
        let get = |path: &str, authorization| Request {
            path: path.into(),
            authorization,
            ..request("GET", Some("pc:47990"), None, None)
        };

        updater.check_now();
        tokio::time::timeout(Duration::from_secs(3), async {
            while updater.release_status().state == "checking" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let status = route(&web.server, get("/api/status", None), peer).await;
        assert_eq!(status.status, 200);
        let status: serde_json::Value = serde_json::from_slice(&status.body).unwrap();
        assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(status["update_available"], true);
        assert_eq!(status["latest_version"], "99.0.0");

        let now = crate::now_unix();
        let auth = make_device_auth_header(&deck.id, &key, now);
        for route_path in ["/api/update/manifest", "/api/update/client"] {
            for unauthorized in [
                None,
                Some("Bearer browser_token".into()),
                Some(make_device_auth_header(&deck.id, &key, now - 301)),
                Some(make_device_auth_header(&other.id, &key, now)),
                Some(make_device_auth_header(&deck.id, &[7; 32], now)),
            ] {
                let response = route(&web.server, get(route_path, unauthorized), peer).await;
                assert_eq!(response.status, 401, "{route_path}");
                assert!(response.download.is_none());
            }
        }

        let hash = blake3::hash(binary).to_hex().to_string();
        let manifest = route(&web.server, get("/api/update/manifest", Some(auth.clone())), peer).await;
        assert_eq!(manifest.status, 200);
        let manifest: serde_json::Value = serde_json::from_slice(&manifest.body).unwrap();
        assert_eq!(manifest, serde_json::json!({
            "available": true, "version": "99.0.0", "protocol": PROTOCOL_VERSION,
            "size": binary.len(), "blake3": hash,
        }));

        let download = route(&web.server, get("/api/update/client", Some(auth.clone())), peer).await;
        assert_eq!(download.status, 200);
        let (stream, mut reader) = tokio::io::duplex(256);
        let send = tokio::spawn(download.send(stream));
        let mut raw = Vec::new();
        reader.read_to_end(&mut raw).await.unwrap();
        send.await.unwrap().unwrap();
        let head_end = raw.windows(4).position(|part| part == b"\r\n\r\n").unwrap() + 4;
        let head = std::str::from_utf8(&raw[..head_end]).unwrap();
        assert!(head.contains("Content-Type: application/octet-stream\r\n"));
        assert!(head.contains(&format!("X-StreamDeck-Blake3: {hash}\r\n")));
        assert_eq!(&raw[head_end..], binary);

        let legacy_auth = make_device_auth_header("legacy", &derive_key(psk, "streamdeck-ota-auth-v1"), now);
        assert_eq!(route(&web.server, get("/api/update/manifest", Some(legacy_auth)), peer).await.status, 200);
        assert!(devices.remove_device(&deck.id).unwrap());
        assert_eq!(route(&web.server, get("/api/update/client", Some(auth)), peer).await.status, 401);
        drop(web);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
