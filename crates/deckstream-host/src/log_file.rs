//! Logs to the terminal and to a file, so a session that felt bad can be looked at afterwards.

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;

const MAX_BYTES: u64 = 4 << 20;

struct Tee(Option<File>);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Neither a closed terminal nor a full disk may stop the stream.
        let _ = io::stderr().write_all(buf);
        if let Some(file) = &mut self.0 {
            let _ = file.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn path() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))?;
    Some(state.join("deckstream").join("host.log"))
}

fn open(path: &PathBuf) -> io::Result<File> {
    std::fs::create_dir_all(path.parent().unwrap_or(path))?;
    if path.metadata().is_ok_and(|m| m.len() > MAX_BYTES) {
        std::fs::rename(path, path.with_extension("old.log"))?;
    }
    let mut options = File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.create(true).append(true).open(path)
}

/// Benchmarks and tests (`--local-only`) stay out of the file.
pub fn init() {
    let file = path()
        .filter(|_| !std::env::args().any(|a| a == "--local-only"))
        .and_then(|p| open(&p).map_err(|e| eprintln!("No log file ({}): {e}", p.display())).ok());
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(Tee(file))))
        .init();
}
