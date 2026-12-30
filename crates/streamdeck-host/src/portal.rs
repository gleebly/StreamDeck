use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";

/// How long a portal dialog or call may stay unanswered before a shutdown signal is noticed.
const SHUTDOWN_POLL: Duration = Duration::from_millis(200);

/// Keeps the KDE xdg-desktop-portal ScreenCast session alive, and opens PipeWire connections to its stream.
#[derive(Clone)]
pub struct PortalCapture {
    pub node_id: u32,
    connection: Connection,
    session_handle: OwnedObjectPath,
    runtime: tokio::runtime::Handle,
    closed: tokio::sync::watch::Receiver<bool>,
    restore_token: Option<String>,
    virtual_only: bool,
    shutdown: fn() -> bool,
}

impl std::fmt::Debug for PortalCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortalCapture")
            .field("node_id", &self.node_id)
            .field("session_handle", &self.session_handle)
            .finish_non_exhaustive()
    }
}

impl PortalCapture {
    /// A new PipeWire connection to this session's stream, close-on-exec, for one capture pipeline.
    ///
    /// Each pipeline needs its own: `pipewiresrc` closes the connection it was given when it stops, and a
    /// second client cannot start on a socket that the first already spoke on (a `dup` shares the socket).
    /// Blocks the calling thread for one D-Bus round trip, at most `OPEN_REMOTE_TIMEOUT`.
    pub fn open_pipewire_fd(&self) -> Result<OwnedFd> {
        if *self.closed.borrow() {
            bail!("Portal ScreenCast session is closed");
        }
        const OPEN_REMOTE_TIMEOUT: Duration = Duration::from_secs(2);
        let call = async {
            let proxy =
                zbus::Proxy::new(&self.connection, PORTAL_BUS, PORTAL_PATH, SCREENCAST_IFACE)
                    .await?;
            let open_opts: HashMap<&str, Value<'_>> = HashMap::new();
            let fd: zbus::zvariant::OwnedFd = tokio::time::timeout(
                OPEN_REMOTE_TIMEOUT,
                proxy.call(
                    "OpenPipeWireRemote",
                    &(ObjectPath::from(self.session_handle.clone()), open_opts),
                ),
            )
            .await
            .context("OpenPipeWireRemote timed out")?
            .context("OpenPipeWireRemote failed")?;
            anyhow::Ok(OwnedFd::from(fd))
        };
        let fd = self.block_on(call)?;
        set_cloexec(&fd).context("Could not mark the portal PipeWire fd close-on-exec")?;
        Ok(fd)
    }

    /// Returns this session if it can still open a live remote, or restores a new session.
    pub fn renegotiate(&self) -> Result<Self> {
        if let Ok(fd) = self.open_pipewire_fd()
            && remote_is_live(&fd)?
            && !*self.closed.borrow()
        {
            return Ok(self.clone());
        }
        self.block_on(open_portal_screencast_with_token(
            self.virtual_only,
            self.restore_token.clone().or_else(load_restore_token),
            self.shutdown,
        ))
    }

    fn block_on<T>(&self, call: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        // The host main loop runs inside a multi-threaded runtime. Capture threads may call from outside it.
        match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => {
                tokio::task::block_in_place(|| self.runtime.block_on(call))
            }
            Ok(_) => bail!("Cannot block on the portal from a single-threaded Tokio runtime"),
            Err(_) => self.runtime.block_on(call),
        }
    }
}

fn remote_is_live(fd: &OwnedFd) -> std::io::Result<bool> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    loop {
        // SAFETY: poll points to one writable pollfd and its descriptor remains owned by fd.
        if unsafe { libc::poll(&mut poll, 1, 0) } >= 0 {
            return Ok(poll.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Keeps `fd` from leaking into child processes (`pactl`, Steam launches).
fn set_cloexec(fd: &OwnedFd) -> std::io::Result<()> {
    // SAFETY: `fd` is a valid open descriptor for the duration of both calls, and F_GETFD / F_SETFD only read
    // and write its descriptor flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: as above.
    if flags & libc::FD_CLOEXEC == 0
        && unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn token_path() -> PathBuf {
    crate::devices::config_dir().join("portal_token")
}

fn read_restore_token(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn load_restore_token() -> Option<String> {
    read_restore_token(&token_path())
}

fn save_restore_token(token: &str) {
    let path = token_path();
    if let Err(err) = crate::devices::write_private_atomic(&path, token.as_bytes()) {
        log::warn!("Could not save KDE portal restore token: {err:#}");
    }
}

/// Opens a PipeWire screencast stream via KDE Plasma 6's xdg-desktop-portal.
///
/// When `virtual_only` is true, requests a KWin Virtual Display (like Apollo on Windows);
/// otherwise allows choosing either a physical monitor or a new virtual display.
/// Uses `persist_mode = 2` so you only approve the portal dialog once. Gives up within `SHUTDOWN_POLL` once
/// `shutdown` returns true, so a stop signal is not held up by an open dialog.
pub async fn open_portal_screencast(
    virtual_only: bool,
    reset_token: bool,
    shutdown: fn() -> bool,
) -> Result<PortalCapture> {
    let saved_token = if reset_token {
        None
    } else {
        load_restore_token()
    };
    open_portal_screencast_with_token(virtual_only, saved_token, shutdown).await
}

async fn open_portal_screencast_with_token(
    virtual_only: bool,
    saved_token: Option<String>,
    shutdown: fn() -> bool,
) -> Result<PortalCapture> {
    let conn = Connection::session()
        .await
        .context("Failed to connect to D-Bus session bus (is KDE/Wayland running?)")?;

    let proxy = zbus::Proxy::new(&conn, PORTAL_BUS, PORTAL_PATH, SCREENCAST_IFACE).await?;
    let unique = conn
        .unique_name()
        .context("D-Bus connection missing unique name")?
        .trim_start_matches(':')
        .replace('.', "_");

    let rand_id: u32 = rand::random();

    // 1. CreateSession
    let session_token = format!("ds_sess_{rand_id}");
    let req_token = format!("ds_req_create_{rand_id}");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{req_token}");

    let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
    create_opts.insert("handle_token", Value::from(req_token.as_str()));
    create_opts.insert("session_handle_token", Value::from(session_token.as_str()));

    let res = call_portal_request(
        &conn,
        &proxy,
        "CreateSession",
        &req_path,
        (create_opts,),
        shutdown,
    )
    .await?;
    let session_handle_str: String = res
        .get("session_handle")
        .and_then(|v| String::try_from(v.clone()).ok())
        .context("Portal CreateSession did not return session_handle")?;
    let session_handle = OwnedObjectPath::try_from(session_handle_str)?;
    log::info!("Portal ScreenCast session created: {}", session_handle.as_str());
    let session_proxy =
        zbus::Proxy::new(&conn, PORTAL_BUS, session_handle.as_str(), SESSION_IFACE).await?;
    let mut closed_signal = session_proxy.receive_signal("Closed").await?;
    let (closed_tx, closed) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        use zbus::export::ordered_stream::OrderedStreamExt;
        tokio::select! {
            _ = closed_signal.next() => { let _ = closed_tx.send(true); }
            _ = closed_tx.closed() => {}
        }
    });

    // 2. SelectSources (types: 1=MONITOR, 4=VIRTUAL; cursor_mode: 2=EMBEDDED; persist_mode: 2=PERMANENT)
    let req_token = format!("ds_req_select_{rand_id}");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{req_token}");

    let mut select_opts: HashMap<&str, Value<'_>> = HashMap::new();
    select_opts.insert("handle_token", Value::from(req_token.as_str()));
    let source_types: u32 = if virtual_only { 4 } else { 1 | 4 };
    select_opts.insert("types", Value::from(source_types));
    select_opts.insert("multiple", Value::from(false));
    select_opts.insert("cursor_mode", Value::from(2u32));
    select_opts.insert("persist_mode", Value::from(2u32));

    if let Some(ref tok) = saved_token {
        log::info!("Reusing saved KDE portal restore_token (no popup expected)");
        select_opts.insert("restore_token", Value::from(tok.as_str()));
    }

    let _ = call_portal_request(
        &conn,
        &proxy,
        "SelectSources",
        &req_path,
        (ObjectPath::from(session_handle.clone()), select_opts),
        shutdown,
    )
    .await?;

    // 3. Start
    let req_token = format!("ds_req_start_{rand_id}");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{req_token}");
    let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
    start_opts.insert("handle_token", Value::from(req_token.as_str()));

    log::info!("Starting ScreenCast portal (if a KDE dialog opens, pick a monitor or Virtual Display)...");
    let start_res = call_portal_request(
        &conn,
        &proxy,
        "Start",
        &req_path,
        (ObjectPath::from(session_handle.clone()), "", start_opts),
        shutdown,
    )
    .await?;

    let restore_token = start_res
        .get("restore_token")
        .and_then(|tok| String::try_from(tok.clone()).ok())
        .filter(|tok| !tok.is_empty());
    if let Some(token) = &restore_token {
        save_restore_token(token);
    }

    let streams_val = start_res
        .get("streams")
        .context("Portal Start response missing 'streams'")?;
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = streams_val
        .clone()
        .try_into()
        .context("Failed to parse portal streams array")?;
    let (node_id, _props) = streams
        .first()
        .context("Portal returned empty streams list")?;
    let node_id = *node_id;
    log::info!("Portal ScreenCast active on PipeWire node_id={node_id}");

    // 4. OpenPipeWireRemote happens per capture pipeline (`PortalCapture::open_pipewire_fd`).
    Ok(PortalCapture {
        node_id,
        connection: conn,
        session_handle,
        runtime: tokio::runtime::Handle::current(),
        closed,
        restore_token: restore_token.or(saved_token),
        virtual_only,
        shutdown,
    })
}

async fn call_portal_request<B>(
    conn: &Connection,
    proxy: &zbus::Proxy<'_>,
    method: &str,
    expected_req_path: &str,
    body: B,
    shutdown: fn() -> bool,
) -> Result<HashMap<String, OwnedValue>>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    use zbus::export::ordered_stream::OrderedStreamExt;

    let req_proxy = zbus::Proxy::new(conn, PORTAL_BUS, expected_req_path, REQUEST_IFACE).await?;
    let mut responses = req_proxy.receive_signal("Response").await?;

    let returned_path: OwnedObjectPath = proxy
        .call(method, &body)
        .await
        .with_context(|| format!("Portal {method} call failed"))?;
    if returned_path.as_str() != expected_req_path {
        let actual_proxy =
            zbus::Proxy::new(conn, PORTAL_BUS, returned_path.as_str(), REQUEST_IFACE).await?;
        responses = actual_proxy.receive_signal("Response").await?;
    }

    let timeout_dur = if method == "Start" {
        Duration::from_secs(120)
    } else {
        Duration::from_secs(15)
    };
    // The same `next()` future is polled across slices, so no signal can be lost between them.
    let started = Instant::now();
    let mut next = std::pin::pin!(responses.next());
    let sig = loop {
        if shutdown() {
            bail!("Portal {method} abandoned: shutdown requested");
        }
        let left = timeout_dur.saturating_sub(started.elapsed());
        if left.is_zero() {
            bail!("Portal {method} timed out waiting for Response signal");
        }
        if let Ok(sig) = tokio::time::timeout(left.min(SHUTDOWN_POLL), &mut next).await {
            break sig.with_context(|| format!("Portal {method} closed before Response signal"))?;
        }
    };
    let (code, results): (u32, HashMap<String, OwnedValue>) = sig.body().deserialize()?;
    if code != 0 {
        bail!("Portal {method} cancelled or failed (response code={code})");
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_pipewire_peer_is_detected() {
        let (remote, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let remote = OwnedFd::from(remote);
        assert!(remote_is_live(&remote).unwrap());
        drop(peer);
        assert!(!remote_is_live(&remote).unwrap());
    }

    #[test]
    fn ignores_missing_and_blank_restore_tokens() {
        let path =
            std::env::temp_dir().join(format!("streamdeck-portal-token-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(read_restore_token(&path), None);
        crate::devices::write_private_atomic(&path, b"  \n").unwrap();
        assert_eq!(read_restore_token(&path), None);
        crate::devices::write_private_atomic(&path, b"sample-token\n").unwrap();
        assert_eq!(read_restore_token(&path).as_deref(), Some("sample-token"));
        std::fs::remove_file(path).unwrap();
    }
}
