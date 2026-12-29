//! A local control socket, so that settings can change while the host runs (`scripts/streamdeck-ctl.sh`).
//!
//! `$XDG_RUNTIME_DIR/streamdeck-host.sock` (else `/tmp/streamdeck-host-<uid>.sock`), mode 0600, and only
//! connections from this user are answered. One line in, one line out:
//! On Windows, `host-control.json` supplies the loopback TCP port and an `auth <token> ` prefix for each request.
//!
//! ```text
//! status | web on|off|toggle | virtual on|off|toggle
//! ok web=on virtual=off      (or: err <reason>)
//! ```
//!
//! A line starting with `json ` is a JSON request instead (`JsonControlReq`, up to 16 KiB), for the desktop app; its
//! answer is one line of JSON, `{"ok":true,"data":...}` or `{"ok":false,"error":"<reason>"}`:
//!
//! ```text
//! json {"op":"get_state"}
//! json {"op":"update_config","patch":{"web_port":48000}}
//! json {"op":"list_devices"}
//! json {"op":"rename_device","kind":"native","id":"<id>","name":"Living room Deck"}
//! json {"op":"remove_device","kind":"browser","id":"<id or hash>"}
//! json {"op":"disconnect_session","target":"deck"|"browser"|"all"}
//! json {"op":"cancel_pairing","kind":"browser","peer_ip":"192.168.5.30"}
//! json {"op":"shutdown"}
//! ```
//!
//! The socket is read on a thread of its own; the main loop picks commands up without waiting and answers each.

use crate::config::ConfigPatch;
use anyhow::{Context, Result};
#[cfg(unix)]
use anyhow::bail;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::{
    fs::{FileTypeExt, PermissionsExt},
    net::{UnixListener, UnixStream},
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::time::Duration;

/// The longest command line taken; every real one is a few bytes.
const MAX_LINE: usize = 256;
/// The longest `json ` line taken.
pub const MAX_JSON_LINE: usize = 16_384;
const JSON_PREFIX: &[u8] = b"json ";
/// At most this much of what a client sent past its line is read away before closing (see `serve_client`).
const MAX_DRAIN: usize = 64 * 1024;
/// How long a client has to send its line and to take the answer.
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the main loop has to answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Commands waiting for the main loop.
pub const QUEUE: usize = 8;
/// How often the accept loop looks whether it should stop.
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    On,
    Off,
    Toggle,
}

impl Switch {
    pub fn apply(self, current: bool) -> bool {
        match self {
            Switch::On => true,
            Switch::Off => false,
            Switch::Toggle => !current,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlCommand {
    Status,
    Web(Switch),
    Virtual(Switch),
}

/// A command and where its one-line answer goes.
pub type ControlRequest = (ControlCommand, SyncSender<String>);

/// Which kind of paired device a JSON request is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKindParam {
    Native,
    Browser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectTarget {
    Deck,
    Browser,
    All,
}

/// A request after `json ` on the control socket. Requests without fields are written `GetState {}` rather than
/// `GetState`: serde lets unknown fields through on a unit variant, and a typo has to be refused.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum JsonControlReq {
    GetState {},
    CheckUpdate {},
    ApplyUpdate {},
    UpdateConfig { patch: ConfigPatch },
    ListDevices {},
    RenameDevice { kind: DeviceKindParam, id: String, name: String },
    RemoveDevice { kind: DeviceKindParam, id: String },
    DisconnectSession { target: DisconnectTarget },
    CancelPairing { kind: DeviceKindParam, peer_ip: String },
    Shutdown {},
}

/// A JSON request and where its one-line answer goes.
pub type JsonControlRequest = (JsonControlReq, SyncSender<String>);

/// `{"ok":true,"data":...}`, on one line.
pub fn json_ok(data: serde_json::Value) -> String {
    serde_json::json!({ "ok": true, "data": data }).to_string()
}

/// `{"ok":false,"error":"..."}`, on one line.
pub fn json_err(error: impl std::fmt::Display) -> String {
    serde_json::json!({ "ok": false, "error": error.to_string() }).to_string()
}

/// One line from a client.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Text(String),
    /// What follows `json `.
    Json(String),
}

pub fn parse_command(line: &str) -> Result<ControlCommand, &'static str> {
    let mut words = line.split_ascii_whitespace();
    let (first, second, rest) = (words.next(), words.next(), words.next());
    if rest.is_some() {
        return Err("too many words");
    }
    let switch = |word: Option<&str>| match word {
        Some("on") => Ok(Switch::On),
        Some("off") => Ok(Switch::Off),
        Some("toggle") => Ok(Switch::Toggle),
        _ => Err("expected on, off or toggle"),
    };
    match (first, second) {
        (Some("status"), None) => Ok(ControlCommand::Status),
        (Some("web"), word) => switch(word).map(ControlCommand::Web),
        (Some("virtual"), word) => switch(word).map(ControlCommand::Virtual),
        _ => Err("unknown command"),
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: getuid(2) takes no arguments, touches no memory of ours and cannot fail.
    unsafe { libc::getuid() }
}

/// `$XDG_RUNTIME_DIR/streamdeck-host.sock`, else `/tmp/streamdeck-host-<uid>.sock`.
#[cfg(unix)]
pub fn default_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("streamdeck-host.sock"),
        None => PathBuf::from(format!("/tmp/streamdeck-host-{}.sock", current_uid())),
    }
}

#[cfg(target_os = "windows")]
pub fn default_socket_path() -> PathBuf {
    let non_empty = |key| std::env::var_os(key).filter(|value| !value.is_empty()).map(PathBuf::from);
    match non_empty("LOCALAPPDATA") {
        Some(dir) => dir.join("streamdeck").join("host-control.json"),
        None => non_empty("TEMP").unwrap_or_else(std::env::temp_dir).join("streamdeck-host-control.json"),
    }
}

/// The user on the other end of a connection, from the kernel (SO_PEERCRED), not from anything it sent.
#[cfg(unix)]
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is an open Unix socket owned by `stream`, `cred` is a writable ucred that outlives the
    // call, and `len` holds its exact size, which is what SO_PEERCRED fills.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(cred.uid)
}

pub struct ControlServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ControlServer {
    /// Binds `path` (replacing a stale socket left by a host that died) and answers on a thread of its own.
    ///
    /// The caller must already hold the host's single-instance lock (the UDP port), so that a socket found at
    /// `path` cannot belong to a running host.
    /// Without JSON requests. The host itself uses `start_with_json`.
    #[cfg(all(test, unix))]
    pub fn start(path: PathBuf, commands: SyncSender<ControlRequest>) -> Result<Self> {
        Self::start_with_json(path, commands, None)
    }

    /// `start`, with `json ` requests going to `json`; without it they are refused.
    #[cfg(unix)]
    pub fn start_with_json(
        path: PathBuf,
        commands: SyncSender<ControlRequest>,
        json: Option<SyncSender<JsonControlRequest>>,
    ) -> Result<Self> {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(&path)
                .with_context(|| format!("removing the stale control socket {}", path.display()))?,
            Ok(_) => bail!("{} exists and is not a socket; leaving it alone", path.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("looking at {}", path.display())),
        }
        let listener =
            UnixListener::bind(&path).with_context(|| format!("binding the control socket {}", path.display()))?;
        let ready = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("making {} private", path.display()))
            .and_then(|()| listener.set_nonblocking(true).context("making the control socket non-blocking"));
        if let Err(e) = ready {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("ds-ctl".into())
            .spawn(move || accept_loop(&listener, &commands, json.as_ref(), &stopping))
            .context("starting the control socket thread");
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
        };
        Ok(Self { path, stop, thread: Some(thread) })
    }

    #[cfg(target_os = "windows")]
    pub fn start_with_json(
        path: PathBuf,
        commands: SyncSender<ControlRequest>,
        json: Option<SyncSender<JsonControlRequest>>,
    ) -> Result<Self> {
        loopback::start(path, commands, json)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::error!("Control socket thread panicked");
        }
        if let Err(e) = std::fs::remove_file(&self.path)
            && e.kind() != ErrorKind::NotFound
        {
            log::warn!("Could not remove the control socket {}: {e}", self.path.display());
        }
    }
}

#[cfg(unix)]
fn accept_loop(
    listener: &UnixListener,
    commands: &SyncSender<ControlRequest>,
    json: Option<&SyncSender<JsonControlRequest>>,
    stop: &AtomicBool,
) {
    let me = current_uid();
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Err(e) = serve_client(stream, commands, json, me) {
                    log::debug!("Control socket: {e:#}");
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(POLL),
            Err(e) => {
                log::warn!("Control socket: accept failed: {e}");
                std::thread::sleep(POLL);
            }
        }
    }
}

/// Reads one line, has the main loop answer it, and writes the answer back. Clients are taken one at a time, each
/// within a few seconds, so a stuck one holds up the others only briefly.
#[cfg(unix)]
fn serve_client(
    stream: UnixStream,
    commands: &SyncSender<ControlRequest>,
    json: Option<&SyncSender<JsonControlRequest>>,
    me: u32,
) -> Result<()> {
    let uid = peer_uid(&stream).context("reading the peer's credentials")?;
    if uid != me {
        log::warn!("Control socket: refused a connection from uid {uid}");
        return Ok(());
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let reply = dispatch(read_line(&stream), commands, json);
    let mut writer = &stream;
    writer.write_all(reply.as_bytes())?;
    writer.write_all(b"\n")?;
    // Linux resets a Unix stream closed with bytes still unread, and the client then loses the answer (a line too
    // long, say). Whatever has already arrived, up to a bound, is discarded first; nothing is waited for.
    stream.set_nonblocking(true)?;
    drain(&stream);
    Ok(())
}

fn drain(mut stream: impl Read) {
    let mut rest = [0u8; 4096];
    let mut drained = 0;
    while drained < MAX_DRAIN {
        match stream.read(&mut rest) {
            Ok(n) if n > 0 => drained += n,
            _ => break,
        }
    }
}

fn dispatch(
    line: Result<Line, (&'static str, bool)>,
    commands: &SyncSender<ControlRequest>,
    json: Option<&SyncSender<JsonControlRequest>>,
) -> String {
    match line {
        Ok(Line::Text(line)) => match parse_command(&line) {
            Ok(command) => ask_main_loop(command, commands, |why| format!("err {why}")),
            Err(why) => format!("err {why}"),
        },
        Ok(Line::Json(body)) => match (json, serde_json::from_str::<JsonControlReq>(&body)) {
            (None, _) => json_err("json requests are not available"),
            (Some(json), Ok(request)) => ask_main_loop(request, json, |why| json_err(why)),
            (Some(_), Err(e)) => json_err(format!("bad request: {e}")),
        },
        Err((why, true)) => json_err(why),
        Err((why, false)) => format!("err {why}"),
    }
}

/// The longest line `start` may be the beginning of: a JSON one while it still reads like `json `.
fn line_cap(start: &[u8]) -> usize {
    if JSON_PREFIX.starts_with(&start[..start.len().min(JSON_PREFIX.len())]) { MAX_JSON_LINE } else { MAX_LINE }
}

/// One line without its line ending: a command of at most `MAX_LINE` bytes, or `json ` and a request of at most
/// `MAX_JSON_LINE` bytes in all. Reading stops as soon as the line is too long for what it is. An error says whether
/// the line was a JSON one, so that the answer can be too.
fn read_line(stream: impl Read) -> Result<Line, (&'static str, bool)> {
    let mut buf = Vec::with_capacity(64);
    let mut reader = BufReader::new(stream.take(MAX_JSON_LINE as u64 + 1));
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                let json = buf.starts_with(JSON_PREFIX);
                return Err(match e.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => ("timed out", json),
                    _ => ("read failed", json),
                });
            }
        };
        if available.is_empty() {
            break;
        }
        let (used, done) = match available.iter().position(|&b| b == b'\n') {
            Some(end) => (end + 1, true),
            None => (available.len(), false),
        };
        buf.extend_from_slice(&available[..used]);
        reader.consume(used);
        if done || buf.len() > line_cap(&buf) {
            break;
        }
    }
    let json = buf.starts_with(JSON_PREFIX);
    let cap = if json { MAX_JSON_LINE } else { MAX_LINE };
    if buf.last() == Some(&b'\n') {
        buf.pop();
    } else if buf.len() > cap {
        return Err(("line too long", json));
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if buf.len() > cap {
        return Err(("line too long", json));
    }
    let text = String::from_utf8(buf).map_err(|_| ("not text", json))?;
    Ok(match text.strip_prefix("json ") {
        Some(body) => Line::Json(body.to_string()),
        None => Line::Text(text),
    })
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) mod loopback {
    use super::*;
    use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};

    const AUTH_PREFIX: &[u8] = b"auth ";
    const TOKEN_LEN: usize = 64;
    const HEADER_LEN: usize = AUTH_PREFIX.len() + TOKEN_LEN + 1;

    #[derive(Serialize, Deserialize)]
    struct Metadata {
        port: u16,
        token: String,
        pid: u32,
    }

    pub(super) fn start(
        path: PathBuf,
        commands: SyncSender<ControlRequest>,
        json: Option<SyncSender<JsonControlRequest>>,
    ) -> Result<ControlServer> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("binding the loopback control socket")?;
        listener.set_nonblocking(true).context("making the loopback control socket non-blocking")?;
        let bytes: [u8; TOKEN_LEN / 2] = rand::random();
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let metadata = Metadata { port: listener.local_addr()?.port(), token, pid: std::process::id() };
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        crate::devices::write_private_atomic(&path, &serde_json::to_vec(&metadata)?)?;
        let mut server = ControlServer { path, stop, thread: None };
        server.thread = Some(std::thread::Builder::new()
            .name("ds-ctl".into())
            .spawn(move || accept_loop(&listener, &commands, json.as_ref(), &stopping, metadata.token.as_bytes()))
            .context("starting the loopback control socket thread")?);
        Ok(server)
    }

    fn accept_loop(
        listener: &TcpListener,
        commands: &SyncSender<ControlRequest>,
        json: Option<&SyncSender<JsonControlRequest>>,
        stop: &AtomicBool,
        token: &[u8],
    ) {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if let Err(e) = serve_client(stream, commands, json, token) {
                        log::debug!("Control socket: {e:#}");
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(POLL),
                Err(e) => {
                    log::warn!("Control socket: accept failed: {e}");
                    std::thread::sleep(POLL);
                }
            }
        }
    }

    fn serve_client(
        stream: TcpStream,
        commands: &SyncSender<ControlRequest>,
        json: Option<&SyncSender<JsonControlRequest>>,
        token: &[u8],
    ) -> Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;

        let mut reader = BufReader::new(&stream);
        let mut header = Vec::with_capacity(HEADER_LEN);
        let received = (&mut reader).take(HEADER_LEN as u64).read_until(b'\n', &mut header);
        let reply = if received.is_ok()
            && let Some(candidate) = header.strip_prefix(AUTH_PREFIX).and_then(|line| line.strip_suffix(b" "))
            && crate::ct_eq(candidate, token)
        {
            dispatch(read_line(reader), commands, json)
        } else {
            // Find the command prefix even if the token had the wrong length. Only the reply format depends on it.
            if header.starts_with(AUTH_PREFIX) && !header.ends_with(b"\n") {
                let _ = (&mut reader).take(MAX_LINE as u64).read_until(b'\n', &mut header);
            }
            let request = header.strip_prefix(AUTH_PREFIX)
                .and_then(|line| line.iter().position(|&byte| byte == b' ').map(|space| &line[space + 1..]))
                .unwrap_or(&header);
            if request.starts_with(JSON_PREFIX) {
                r#"{"ok":false,"error":"unauthorized"}"#.into()
            } else {
                "err unauthorized".into()
            }
        };
        let mut writer = &stream;
        writer.write_all(reply.as_bytes())?;
        writer.write_all(b"\n")?;
        stream.shutdown(Shutdown::Write)?;
        stream.set_nonblocking(true)?;
        drain(&stream);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn send(port: u16, request: &str) -> String {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            assert_eq!(stream.peer_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        }

        #[test]
        fn publishes_metadata_dispatches_authenticated_requests_and_removes_metadata() {
            let dir = std::env::temp_dir().join(format!("streamdeck-loopback-{}", rand::random::<u64>()));
            let path = dir.join("host-control.json");
            let (tx, rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
            let (json_tx, json_rx) = mpsc::sync_channel::<JsonControlRequest>(QUEUE);
            let server = start(path.clone(), tx, Some(json_tx)).unwrap();
            let meta: Metadata = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(server.path(), path);
            assert!(!path.with_extension("json.tmp").exists());
            assert_ne!(meta.port, 0);
            assert_eq!(meta.pid, std::process::id());
            assert_eq!(meta.token.len(), TOKEN_LEN);
            assert!(meta.token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));

            let text_loop = std::thread::spawn(move || {
                while let Ok((command, reply)) = rx.recv() {
                    assert_eq!(command, ControlCommand::Status);
                    reply.send("ok web=off virtual=on".into()).unwrap();
                }
            });
            let json_loop = std::thread::spawn(move || {
                let mut seen = Vec::new();
                while let Ok((request, reply)) = json_rx.recv() {
                    let data = match request {
                        JsonControlReq::GetState {} => serde_json::json!({"state": "ready"}),
                        JsonControlReq::Shutdown {} => serde_json::json!({"stopping": true}),
                        other => panic!("unexpected request {other:?}"),
                    };
                    reply.send(json_ok(data)).unwrap();
                    seen.push(request);
                }
                seen
            });
            let auth = |command: &str| send(meta.port, &format!("auth {} {command}\n", meta.token));
            let state = r#"json {"op":"get_state"}"#;
            let ready = format!("{}\n", json_ok(serde_json::json!({"state": "ready"})));
            assert_eq!(auth(state), ready);
            assert_eq!(auth(r#"json {"op":"shutdown"}"#), format!("{}\n", json_ok(serde_json::json!({"stopping": true}))));
            assert_eq!(auth("status"), "ok web=off virtual=on\n");

            let unauthorized = "{\"ok\":false,\"error\":\"unauthorized\"}\n";
            let wrong = format!("{}{}", if meta.token.starts_with('0') { "1" } else { "0" }, &meta.token[1..]);
            for request in [
                format!("{state}\n"),
                format!("auth {wrong} {state}\n"),
                format!("auth {} {state}\n", &meta.token[..TOKEN_LEN - 1]),
                format!("auth {}0 {state}\n", meta.token),
                format!("auth {}\t {state}\n", meta.token),
            ] {
                assert_eq!(send(meta.port, &request), unauthorized);
            }
            assert_eq!(send(meta.port, "status\n"), "err unauthorized\n");

            let text_at_cap = format!("status{}", " ".repeat(MAX_LINE - "status".len()));
            assert_eq!(auth(&text_at_cap), "ok web=off virtual=on\n");
            assert_eq!(auth(&format!("{text_at_cap} ")), "err line too long\n");
            let json_at_cap = format!("{state}{}", " ".repeat(MAX_JSON_LINE - state.len()));
            assert_eq!(auth(&json_at_cap), ready);
            assert_eq!(auth(&format!("{json_at_cap} ")), format!("{}\n", json_err("line too long")));

            drop(server);
            assert!(!path.exists());
            text_loop.join().unwrap();
            assert_eq!(json_loop.join().unwrap(), [JsonControlReq::GetState {}, JsonControlReq::Shutdown {}, JsonControlReq::GetState {}]);
            std::fs::remove_dir(&dir).unwrap();
        }
    }
}

/// Hands `request` to the main loop and waits for its answer; `err` words a failure the way the line expects.
fn ask_main_loop<R>(
    request: R,
    commands: &SyncSender<(R, SyncSender<String>)>,
    err: impl Fn(&str) -> String,
) -> String {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    match commands.try_send((request, reply_tx)) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => return err("busy, try again"),
        Err(TrySendError::Disconnected(_)) => return err("the host is stopping"),
    }
    match reply_rx.recv_timeout(REPLY_TIMEOUT) {
        Ok(reply) => reply,
        Err(RecvTimeoutError::Timeout) => err("the host did not answer in time"),
        Err(RecvTimeoutError::Disconnected) => err("the host dropped the command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_command() {
        use ControlCommand::*;
        for (line, want) in [
            ("status", Status),
            ("  status  ", Status),
            ("web on", Web(Switch::On)),
            ("web off", Web(Switch::Off)),
            ("web\ttoggle", Web(Switch::Toggle)),
            ("virtual on", Virtual(Switch::On)),
            ("virtual off", Virtual(Switch::Off)),
            ("virtual toggle", Virtual(Switch::Toggle)),
        ] {
            assert_eq!(parse_command(line), Ok(want), "{line:?}");
        }
    }

    #[test]
    fn refuses_anything_else() {
        for line in [
            "",
            "   ",
            "Status",
            "status now",
            "web",
            "web maybe",
            "web on off",
            "virtual",
            "virtual ON",
            "reboot",
            "web on; rm -rf /",
            "\u{1F600}",
        ] {
            assert!(parse_command(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn switches_apply_to_the_current_state() {
        for current in [false, true] {
            assert!(Switch::On.apply(current));
            assert!(!Switch::Off.apply(current));
            assert_eq!(Switch::Toggle.apply(current), !current);
        }
    }

    #[cfg(unix)]
    fn temp_socket(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("streamdeck-ctl-{name}-{}.sock", std::process::id()))
    }

    #[cfg(unix)]
    fn send(path: &Path, request: &[u8]) -> String {
        let mut conn = UnixStream::connect(path).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        conn.write_all(request).unwrap();
        // Ends the request, so a line without a newline is read as complete rather than waited on.
        conn.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        conn.read_to_string(&mut reply).unwrap();
        reply
    }

    #[test]
    #[cfg(unix)]
    fn answers_over_a_live_socket() {
        let path = temp_socket("live");
        // A stale socket from a host that died is replaced.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let (tx, rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
        let server = ControlServer::start(path.clone(), tx).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // A stand-in for the main loop: web toggles, everything else reports.
        let main_loop = std::thread::spawn(move || {
            let mut web = true;
            let mut seen = Vec::new();
            while let Ok((command, reply)) = rx.recv() {
                if let ControlCommand::Web(s) = command {
                    web = s.apply(web);
                }
                seen.push(command);
                let _ = reply.send(format!("ok web={} virtual=off", if web { "on" } else { "off" }));
            }
            seen
        });

        assert_eq!(send(&path, b"status\n"), "ok web=on virtual=off\n");
        assert_eq!(send(&path, b"web toggle\r\n"), "ok web=off virtual=off\n");
        assert_eq!(send(&path, b"web on"), "ok web=on virtual=off\n", "a line without its newline still counts");
        assert_eq!(send(&path, b"launch missiles\n"), "err unknown command\n");
        assert_eq!(send(&path, &[b'a'; MAX_LINE + 10]), "err line too long\n");
        assert_eq!(send(&path, b"\xff\xfe\n"), "err not text\n");

        drop(server);
        assert!(!path.exists(), "the socket file goes with the server");
        let seen = main_loop.join().unwrap();
        assert_eq!(seen, [ControlCommand::Status, ControlCommand::Web(Switch::Toggle), ControlCommand::Web(Switch::On)]);
    }

    #[test]
    #[cfg(unix)]
    fn tells_the_client_when_the_host_is_gone() {
        let path = temp_socket("gone");
        let (tx, rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
        let server = ControlServer::start(path.clone(), tx).unwrap();
        drop(rx);
        assert_eq!(send(&path, b"status\n"), "err the host is stopping\n");
        drop(server);
    }

    #[test]
    #[cfg(unix)]
    fn leaves_a_file_that_is_not_a_socket_alone() {
        let path = temp_socket("file");
        std::fs::write(&path, "keep me").unwrap();
        let (tx, _rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
        assert!(ControlServer::start(path.clone(), tx).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn parses_every_json_request() {
        use JsonControlReq::*;
        let parse = |s: &str| serde_json::from_str::<JsonControlReq>(s);
        assert_eq!(parse(r#"{"op":"get_state"}"#).unwrap(), GetState {});
        assert_eq!(parse(r#"{"op":"check_update"}"#).unwrap(), CheckUpdate {});
        assert_eq!(parse(r#"{"op":"apply_update"}"#).unwrap(), ApplyUpdate {});
        assert_eq!(parse(r#"{"op":"list_devices"}"#).unwrap(), ListDevices {});
        assert_eq!(parse(r#"{"op":"shutdown"}"#).unwrap(), Shutdown {});
        assert_eq!(
            parse(r#"{"op":"update_config","patch":{"web_port":48000,"monitor":"DP-2"}}"#).unwrap(),
            UpdateConfig {
                patch: ConfigPatch { web_port: Some(48000), monitor: Some("DP-2".into()), ..ConfigPatch::default() }
            }
        );
        assert_eq!(
            parse(r#"{"op":"rename_device","kind":"native","id":"ab","name":"Deck"}"#).unwrap(),
            RenameDevice { kind: DeviceKindParam::Native, id: "ab".into(), name: "Deck".into() }
        );
        assert_eq!(
            parse(r#"{"op":"remove_device","kind":"browser","id":"cd"}"#).unwrap(),
            RemoveDevice { kind: DeviceKindParam::Browser, id: "cd".into() }
        );
        for (target, want) in [("deck", DisconnectTarget::Deck), ("browser", DisconnectTarget::Browser), ("all", DisconnectTarget::All)] {
            assert_eq!(
                parse(&format!(r#"{{"op":"disconnect_session","target":"{target}"}}"#)).unwrap(),
                DisconnectSession { target: want }
            );
        }
        assert_eq!(
            parse(r#"{"op":"cancel_pairing","kind":"browser","peer_ip":"192.168.5.30"}"#).unwrap(),
            CancelPairing { kind: DeviceKindParam::Browser, peer_ip: "192.168.5.30".into() }
        );
        for bad in [
            "",
            "{",
            "[]",
            r#"{"op":"reboot"}"#,
            r#"{"op":"GetState"}"#,
            r#"{"op":"get_state","extra":1}"#,
            r#"{"op":"shutdown","extra":1}"#,
            r#"{"op":"check_update","extra":1}"#,
            r#"{"op":"apply_update","extra":1}"#,
            r#"{"op":"shutdown","extra":1}"#,
            r#"{"op":"list_devices","kind":"native"}"#,
            r#"{"op":"remove_device","kind":"usb","id":"cd"}"#,
            r#"{"op":"remove_device","kind":"native"}"#,
            r#"{"op":"disconnect_session","target":"everyone"}"#,
            r#"{"op":"update_config","patch":{"web_port":"48000"}}"#,
            r#"{"op":"update_config","patch":{"unknown":true}}"#,
            r#"{"op":"update_config","patch":{"web_port":70000}}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn json_answers_are_one_line() {
        assert_eq!(json_ok(serde_json::json!({"a":"x\ny"})), r#"{"data":{"a":"x\ny"},"ok":true}"#);
        let err = json_err("line\ntoo long");
        assert!(!err.contains('\n'), "{err}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&err).unwrap()["ok"], false);
    }

    #[test]
    #[cfg(unix)]
    fn answers_json_requests_over_a_live_socket() {
        let path = temp_socket("json");
        let (tx, rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
        let (json_tx, json_rx) = mpsc::sync_channel::<JsonControlRequest>(QUEUE);
        let server = ControlServer::start_with_json(path.clone(), tx, Some(json_tx)).unwrap();
        let text_loop = std::thread::spawn(move || {
            while let Ok((_, reply)) = rx.recv() {
                let _ = reply.send("ok web=on virtual=on".into());
            }
        });
        let json_loop = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Ok((request, reply)) = json_rx.recv() {
                let _ = reply.send(json_ok(serde_json::json!({ "op": format!("{request:?}") })));
                seen.push(request);
            }
            seen
        });

        // The text commands are as they were.
        assert_eq!(send(&path, b"status\n"), "ok web=on virtual=on\n");
        assert_eq!(send(&path, &[b'a'; MAX_LINE + 10]), "err line too long\n");
        let mut long_text = vec![b's'; MAX_LINE + 1];
        long_text.push(b'\n');
        assert_eq!(send(&path, &long_text), "err line too long\n", "the text cap holds with a newline too");

        let answer = send(&path, b"json {\"op\":\"get_state\"}\n");
        let answer: serde_json::Value = serde_json::from_str(answer.trim_end()).unwrap();
        assert_eq!((answer["ok"].as_bool(), answer["data"]["op"].as_str()), (Some(true), Some("GetState")));
        assert!(send(&path, b"json {\"op\":\"get_state\",\"x\":1}\n").starts_with(r#"{"error":"bad request: "#));

        // Far longer than a text command may be, within the JSON cap.
        let name = "n".repeat(4000);
        let long = format!("json {{\"op\":\"rename_device\",\"kind\":\"native\",\"id\":\"x\",\"name\":\"{name}\"}}\r\n");
        assert!(long.len() > MAX_LINE && long.len() < MAX_JSON_LINE);
        assert!(send(&path, long.as_bytes()).starts_with(r#"{"data":{"op":"RenameDevice"#));

        let bad = send(&path, b"json {\"op\":\"reboot\"}\n");
        let bad: serde_json::Value = serde_json::from_str(bad.trim_end()).unwrap();
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().unwrap().starts_with("bad request: unknown variant `reboot`"), "{bad}");
        assert!(send(&path, b"json {not json\n").starts_with(r#"{"error":"bad request: "#));

        let mut too_long = b"json ".to_vec();
        too_long.extend(std::iter::repeat_n(b' ', MAX_JSON_LINE));
        too_long.push(b'\n');
        assert_eq!(send(&path, &too_long), "{\"error\":\"line too long\",\"ok\":false}\n");
        assert_eq!(send(&path, b"json \xff\n"), "{\"error\":\"not text\",\"ok\":false}\n");

        drop(server);
        text_loop.join().unwrap();
        let seen = json_loop.join().unwrap();
        assert_eq!(seen.len(), 2, "only well-formed requests reach the main loop: {seen:?}");
    }

    #[test]
    #[cfg(unix)]
    fn json_requests_are_refused_without_a_json_channel() {
        let path = temp_socket("nojson");
        let (tx, _rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
        let server = ControlServer::start(path.clone(), tx).unwrap();
        assert_eq!(send(&path, b"json {\"op\":\"get_state\"}\n"), "{\"error\":\"json requests are not available\",\"ok\":false}\n");
        drop(server);
    }
}
