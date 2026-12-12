//! Logs to the terminal and to a file, so a session that felt bad can be looked at afterwards.

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;

const MAX_BYTES: u64 = 4 << 20;

struct Tee {
    path: Option<PathBuf>,
    file: Option<File>,
    written: u64,
}

impl Tee {
    fn maybe_rotate(&mut self) {
        if self.written <= MAX_BYTES {
            return;
        }
        let Some(ref p) = self.path else { return };
        self.file = None;
        let _ = std::fs::rename(p, p.with_extension("old.log"));
        if let Ok(f) = open_append(p) {
            self.written = 0;
            self.file = Some(f);
        }
    }
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Neither a closed terminal nor a full disk may stop the stream.
        let _ = io::stderr().write_all(buf);
        if let Some(file) = &mut self.file
            && file.write_all(buf).is_ok()
        {
            self.written = self.written.saturating_add(buf.len() as u64);
            if self.written > MAX_BYTES {
                self.maybe_rotate();
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

fn path() -> Option<PathBuf> {
    let state = non_empty_env("XDG_STATE_HOME")
        .or_else(|| non_empty_env("LOCALAPPDATA"))
        .map(PathBuf::from)
        .or_else(|| non_empty_env("HOME").map(|home| PathBuf::from(home).join(".local/state")))?;
    Some(state.join("deckstream").join("host.log"))
}

fn open_append(path: &PathBuf) -> io::Result<File> {
    let mut options = File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.create(true).append(true).open(path)
}

fn open(path: &PathBuf) -> io::Result<(File, u64)> {
    std::fs::create_dir_all(path.parent().unwrap_or(path))?;
    if path.metadata().is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    let file = open_append(path)?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok((file, size))
}

/// Benchmarks and tests (`--local-only`) stay out of the file.
pub fn init() {
    let log_path = path().filter(|_| !std::env::args().any(|a| a == "--local-only"));
    let (file, written) = log_path
        .as_ref()
        .and_then(|p| {
            open(p)
                .map_err(|e| eprintln!("No log file ({}): {e}", p.display()))
                .ok()
        })
        .map_or((None, 0), |(f, sz)| (Some(f), sz));
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(Tee {
            path: log_path,
            file,
            written,
        })))
        .init();
}
