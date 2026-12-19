//! A local control socket, so that settings can change while the host runs (`scripts/deckstream-ctl.sh`).
//!
//! `$XDG_RUNTIME_DIR/deckstream-host.sock` (else `/tmp/deckstream-host-<uid>.sock`), mode 0600, and only
//! connections from this user are answered. One line in, one line out:
//!
//! ```text
//! status | web on|off|toggle | virtual on|off|toggle
//! ok web=on virtual=off      (or: err <reason>)
//! ```
//!
//! The socket is read on a thread of its own; the main loop picks commands up without waiting and answers each.

use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::time::Duration;

/// The longest command line taken; every real one is a few bytes.
const MAX_LINE: usize = 256;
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

fn current_uid() -> u32 {
    // SAFETY: getuid(2) takes no arguments, touches no memory of ours and cannot fail.
    unsafe { libc::getuid() }
}

/// `$XDG_RUNTIME_DIR/deckstream-host.sock`, else `/tmp/deckstream-host-<uid>.sock`.
pub fn default_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("deckstream-host.sock"),
        None => PathBuf::from(format!("/tmp/deckstream-host-{}.sock", current_uid())),
    }
}

/// The user on the other end of a connection, from the kernel (SO_PEERCRED), not from anything it sent.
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
    pub fn start(path: PathBuf, commands: SyncSender<ControlRequest>) -> Result<Self> {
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
            .spawn(move || accept_loop(&listener, &commands, &stopping))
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

fn accept_loop(listener: &UnixListener, commands: &SyncSender<ControlRequest>, stop: &AtomicBool) {
    let me = current_uid();
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Err(e) = serve_client(stream, commands, me) {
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
fn serve_client(stream: UnixStream, commands: &SyncSender<ControlRequest>, me: u32) -> Result<()> {
    let uid = peer_uid(&stream).context("reading the peer's credentials")?;
    if uid != me {
        log::warn!("Control socket: refused a connection from uid {uid}");
        return Ok(());
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let reply = match read_line(&stream) {
        Ok(line) => match parse_command(&line) {
            Ok(command) => ask_main_loop(command, commands),
            Err(why) => format!("err {why}"),
        },
        Err(why) => format!("err {why}"),
    };
    let mut writer = &stream;
    writer.write_all(reply.as_bytes())?;
    writer.write_all(b"\n")?;
    // Linux resets a Unix stream closed with bytes still unread, and the client then loses the answer (a line too
    // long, say). Whatever has already arrived, up to a bound, is discarded first; nothing is waited for.
    stream.set_nonblocking(true)?;
    let mut rest = [0u8; 1024];
    let _ = (&stream).read(&mut rest);
    Ok(())
}

/// One line of at most `MAX_LINE` bytes, without its line ending.
fn read_line(stream: &UnixStream) -> Result<String, &'static str> {
    let mut buf = Vec::with_capacity(64);
    let read = BufReader::new(stream.take(MAX_LINE as u64 + 1)).read_until(b'\n', &mut buf);
    match read {
        Ok(_) => {}
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Err("timed out"),
        Err(_) => return Err("read failed"),
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    } else if buf.len() > MAX_LINE {
        return Err("line too long");
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if buf.len() > MAX_LINE {
        return Err("line too long");
    }
    String::from_utf8(buf).map_err(|_| "not text")
}

fn ask_main_loop(command: ControlCommand, commands: &SyncSender<ControlRequest>) -> String {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    match commands.try_send((command, reply_tx)) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => return "err busy, try again".into(),
        Err(TrySendError::Disconnected(_)) => return "err the host is stopping".into(),
    }
    match reply_rx.recv_timeout(REPLY_TIMEOUT) {
        Ok(reply) => reply,
        Err(RecvTimeoutError::Timeout) => "err the host did not answer in time".into(),
        Err(RecvTimeoutError::Disconnected) => "err the host dropped the command".into(),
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

    fn temp_socket(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("deckstream-ctl-{name}-{}.sock", std::process::id()))
    }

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
    fn tells_the_client_when_the_host_is_gone() {
        let path = temp_socket("gone");
        let (tx, rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
        let server = ControlServer::start(path.clone(), tx).unwrap();
        drop(rx);
        assert_eq!(send(&path, b"status\n"), "err the host is stopping\n");
        drop(server);
    }

    #[test]
    fn leaves_a_file_that_is_not_a_socket_alone() {
        let path = temp_socket("file");
        std::fs::write(&path, "keep me").unwrap();
        let (tx, _rx) = mpsc::sync_channel::<ControlRequest>(QUEUE);
        assert!(ControlServer::start(path.clone(), tx).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me");
        std::fs::remove_file(&path).unwrap();
    }
}
