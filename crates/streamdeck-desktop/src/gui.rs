//! The window: a `tao` window holding a `wry` WebView serving the embedded page over the StreamDeck custom protocol.
//!
//! The UI thread only moves messages. Requests from the page go, bounded, to a worker thread; a poller thread reads
//! the host's state every `POLL_EVERY` (so a pairing code shows up within that) or right after a change; both hand
//! their answers back through the event loop's proxy, and the UI thread delivers them with `app::js_delivery`.

use crate::app::{self, UiEnvelope};
use crate::assets;
use crate::ipc_client::Backend;
use anyhow::{Context, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use wry::{NewWindowResponse, WebViewBuilder};

/// How often the host's state is read while nothing happens.
pub const POLL_EVERY: Duration = Duration::from_millis(1500);
/// Requests from the page waiting for the worker.
const QUEUE: usize = 16;
/// The page's background, also the WebView's until the page paints (no white flash).
const BACKGROUND: (u8, u8, u8, u8) = (0x0B, 0x0F, 0x1A, 0xFF);

#[derive(Debug)]
pub enum UserEvent {
    /// A JSON message for the page.
    Deliver(String),
}

fn deliver(proxy: &EventLoopProxy<UserEvent>, message: String) -> bool {
    proxy.send_event(UserEvent::Deliver(message)).is_ok()
}

fn worker(
    backend: Backend,
    requests: Receiver<UiEnvelope>,
    proxy: EventLoopProxy<UserEvent>,
    refresh: SyncSender<()>,
) {
    while let Ok(UiEnvelope { id, req }) = requests.recv() {
        let changes = req.changes_state();
        let result = app::dispatch(&backend, req);
        if let Err(e) = &result {
            log::warn!("Request {id} failed: {e:#}");
        }
        if !deliver(&proxy, app::reply_message(id, result)) {
            break;
        }
        if changes {
            // A full queue means a refresh is already due.
            let _ = refresh.try_send(());
        }
    }
}

fn poller(
    backend: Backend,
    refresh: Receiver<()>,
    proxy: EventLoopProxy<UserEvent>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        let snapshot = backend.snapshot();
        match app::snapshot_message(&snapshot) {
            Ok(message) => {
                if !deliver(&proxy, message) {
                    break;
                }
            }
            Err(e) => log::error!("Could not encode the host's state: {e}"),
        }
        match refresh.recv_timeout(POLL_EVERY) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Hands a message from the page to the worker, or answers it at once when it is refused.
fn on_ipc(body: &str, requests: &SyncSender<UiEnvelope>, proxy: &EventLoopProxy<UserEvent>) {
    let refuse = |id: u32, why: String| {
        log::warn!("Refused a request from the page: {why}");
        deliver(proxy, app::reply_message(id, Err(anyhow::Error::msg(why))));
    };
    match app::parse_message(body) {
        Ok(envelope) => {
            let id = envelope.id;
            match requests.try_send(envelope) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => refuse(id, "busy; try again in a moment".into()),
                Err(TrySendError::Disconnected(_)) => refuse(id, "the app is closing".into()),
            }
        }
        Err((id, why)) => refuse(id, why),
    }
}

pub fn run(backend: Backend) -> Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("StreamDeck")
        .with_inner_size(LogicalSize::new(1080.0, 740.0))
        .with_min_inner_size(LogicalSize::new(820.0, 580.0))
        .build(&event_loop)
        .context("opening the window")?;

    let (requests_tx, requests_rx) = mpsc::sync_channel::<UiEnvelope>(QUEUE);
    let (refresh_tx, refresh_rx) = mpsc::sync_channel::<()>(1);
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (backend, proxy) = (backend.clone(), proxy.clone());
        std::thread::Builder::new()
            .name("ds-desk-worker".into())
            .spawn(move || worker(backend, requests_rx, proxy, refresh_tx))
            .context("starting the worker thread")?;
    }
    {
        let (proxy, stop) = (proxy.clone(), Arc::clone(&stop));
        std::thread::Builder::new()
            .name("ds-desk-poll".into())
            .spawn(move || poller(backend, refresh_rx, proxy, stop))
            .context("starting the poller thread")?;
    }

    let ipc_proxy = proxy.clone();
    #[cfg(unix)]
    let builder = WebViewBuilder::new();
    #[cfg(target_os = "windows")]
    let mut context = {
        // WebView2's default profile would be next to the executable, which can be in Program Files.
        let local = std::env::var_os("LOCALAPPDATA")
            .filter(|dir| !dir.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        wry::WebContext::new(Some(local.join("streamdeck").join("WebView2")))
    };
    #[cfg(target_os = "windows")]
    let builder = WebViewBuilder::new_with_web_context(&mut context);
    let builder = builder
        .with_custom_protocol(assets::SCHEME.into(), |_webview, request| {
            assets::respond(&request)
        })
        .with_url(assets::START_URL)
        .with_background_color(BACKGROUND)
        .with_devtools(false)
        .with_clipboard(true)
        .with_hotkeys_zoom(true)
        // The page never leaves the app: no navigation away, no new windows, no downloads.
        .with_navigation_handler(|url| url.starts_with(assets::START_URL))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_ipc_handler(move |request| on_ipc(request.body(), &requests_tx, &ipc_proxy));

    #[cfg(unix)]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window
            .default_vbox()
            .context("the window has no GTK box to hold the page")?;
        builder
            .build_gtk(vbox)
            .context("creating the WebView (is WebKitGTK 4.1 installed?)")?
    };
    #[cfg(target_os = "windows")]
    let webview = builder
        .build(&window)
        .context("creating the WebView2 control (install Microsoft Edge WebView2 Runtime)")?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        // The window lives as long as the loop.
        let _ = &window;
        match event {
            Event::UserEvent(UserEvent::Deliver(message)) => {
                if let Err(e) = webview.evaluate_script(&app::js_delivery(&message)) {
                    log::warn!("Could not update the page: {e}");
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                stop.store(true, Ordering::Relaxed);
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    })
}
