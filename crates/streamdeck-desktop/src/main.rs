//! StreamDeck Desktop: the companion app for the StreamDeck host on this PC. It shows the host's state, its settings,
//! paired Decks and browsers/TVs (with live pairing codes and a QR code for the browser link), runs the host's
//! lifecycle, and checks that the PC is ready to stream. It talks to the host over its local control interface,
//! and edits the host's files directly while it does not run. The page is embedded and served without any network
//! port.
//!
//! `--check-backend` gathers everything the window would show, plus the full diagnostics, without a window, and
//! prints it as JSON (pairing codes and secrets left out).

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod app;
mod assets;
mod cmd;
mod diagnostics;
mod gui;
mod ipc_client;
mod model;
mod net;
mod offline;
mod qr;
mod service;

use anyhow::Result;
use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "streamdeck-desktop",
    version,
    about = "StreamDeck desktop companion: host settings, device sync and diagnostics"
)]
struct Args {
    /// Check the backend without opening a window: print the app's view of the host as JSON and exit.
    #[arg(long)]
    check_backend: bool,
}

/// What `--check-backend` prints: counts rather than pairing codes, no device keys, PSK or token hashes.
fn check_backend(backend: &ipc_client::Backend) -> Result<serde_json::Value> {
    let snapshot = backend.snapshot();
    let checks = diagnostics::full_checks(&backend.diag_input(&snapshot));
    let qr = snapshot
        .web_urls
        .first()
        .map(|url| match qr::QrCode::encode(url) {
            Ok(code) => serde_json::json!({
                "url": url,
                "version": code.version(),
                "modules": code.size(),
                "mask": code.mask(),
                "svg_bytes": snapshot.qr_svg.as_ref().map_or(0, String::len),
            }),
            Err(e) => serde_json::json!({ "url": url, "error": e.to_string() }),
        });
    let runtime = &snapshot.state.runtime;
    let log_lines = diagnostics::read_recent_logs(50).len();
    Ok(serde_json::json!({
        "app": "streamdeck-desktop",
        "version": env!("CARGO_PKG_VERSION"),
        "socket_path": snapshot.socket_path,
        "host_online": snapshot.host_online,
        "host_error": snapshot.host_error,
        "host_version": snapshot.state.version,
        "host_name": snapshot.state.effective_host_name,
        "uptime_secs": snapshot.state.uptime_secs,
        "config": snapshot.state.config,
        "service": snapshot.service,
        "endpoints": runtime.endpoints,
        "monitors": runtime.monitors,
        "web_running": runtime.web_running,
        "active_sessions": { "deck": runtime.deck_session.is_some(), "browser": runtime.web_session.is_some() },
        "pending_pairings": runtime.pending_pairings.len(),
        "devices": {
            "native": snapshot.devices.native.len(),
            "browser": snapshot.devices.browser.len(),
            "error": snapshot.devices_error,
        },
        "web_urls": snapshot.web_urls,
        "qr": qr,
        "diagnostics": { "summary": diagnostics::summarize(&checks), "checks": checks },
        "log_tail_lines_read": log_lines,
    }))
}

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    if std::env::args_os().any(|arg| {
        ["--check-backend", "--help", "-h", "--version", "-V"]
            .into_iter()
            .any(|flag| arg == flag)
    }) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(dw_process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        // SAFETY: AttachConsole takes a process ID by value. A parent without a console is fine.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    let backend = ipc_client::Backend::from_env();
    if args.check_backend {
        let report = check_backend(&backend)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    gui::run(backend)
}
