use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

/// Keeps the KDE xdg-desktop-portal ScreenCast session & PipeWire FD alive.
pub struct PortalCapture {
    pub pipewire_fd: OwnedFd,
    pub node_id: u32,
    pub _connection: Connection,
    pub _session_handle: OwnedObjectPath,
}

fn token_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".config")
        });
    base.join("deckstream").join("portal_token")
}

fn load_restore_token() -> Option<String> {
    std::fs::read_to_string(token_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn save_restore_token(token: &str) {
    let path = token_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let res = opts
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, token.as_bytes()));
    if let Err(e) = res {
        log::warn!("Could not save portal restore_token to {:?}: {e}", path);
    } else {
        log::info!("Saved KDE portal restore_token to {:?}", path);
    }
}

/// Opens a PipeWire screencast stream via KDE Plasma 6's xdg-desktop-portal.
///
/// When `virtual_only` is true, requests a KWin Virtual Display (like Apollo on Windows);
/// otherwise allows choosing either a physical monitor or a new virtual display.
/// Uses `persist_mode = 2` so you only approve the portal dialog once.
pub async fn open_portal_screencast(virtual_only: bool, reset_token: bool) -> Result<PortalCapture> {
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

    let res = call_portal_request(&conn, &proxy, "CreateSession", &req_path, (create_opts,)).await?;
    let session_handle_str: String = res
        .get("session_handle")
        .and_then(|v| String::try_from(v.clone()).ok())
        .context("Portal CreateSession did not return session_handle")?;
    let session_handle = OwnedObjectPath::try_from(session_handle_str)?;
    log::info!("Portal ScreenCast session created: {}", session_handle.as_str());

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

    let saved_token = if reset_token { None } else { load_restore_token() };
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
    )
    .await?;

    if let Some(tok_val) = start_res.get("restore_token")
        && let Ok(tok) = String::try_from(tok_val.clone())
        && !tok.is_empty()
    {
        save_restore_token(&tok);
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

    // 4. OpenPipeWireRemote
    let open_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = proxy
        .call(
            "OpenPipeWireRemote",
            &(ObjectPath::from(session_handle.clone()), open_opts),
        )
        .await
        .context("OpenPipeWireRemote failed")?;

    Ok(PortalCapture {
        pipewire_fd: fd.into(),
        node_id,
        _connection: conn,
        _session_handle: session_handle,
    })
}

async fn call_portal_request<B>(
    conn: &Connection,
    proxy: &zbus::Proxy<'_>,
    method: &str,
    expected_req_path: &str,
    body: B,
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
        std::time::Duration::from_secs(120)
    } else {
        std::time::Duration::from_secs(15)
    };
    let sig = tokio::time::timeout(timeout_dur, responses.next())
        .await
        .with_context(|| format!("Portal {method} timed out waiting for Response signal"))?
        .with_context(|| format!("Portal {method} closed before Response signal"))?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = sig.body().deserialize()?;
    if code != 0 {
        bail!("Portal {method} cancelled or failed (response code={code})");
    }
    Ok(results)
}
