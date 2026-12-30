//! Logs to the terminal and to a file, so a session that felt bad can be looked at afterwards.

use std::fs::File;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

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
        if rotate(p).is_err() {
            return;
        }
        self.file = None;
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
    Some(state.join("streamdeck").join("host.log"))
}

fn require_regular(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log path is not a regular file",
        )),
        Err(err) => Err(err),
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    match require_regular(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let mut options = File::options();
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.create(true).append(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log path is not a regular file",
        ));
    }
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn rotate(path: &Path) -> io::Result<()> {
    require_regular(path)?;
    let old = path.with_extension("old.log");
    match require_regular(&old) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // Harden the source before publishing it as the rotated log.
    let file = open_append(path)?;
    drop(file);
    std::fs::rename(path, old)
}

fn open(path: &Path) -> io::Result<(File, u64)> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        let mut dirs = std::fs::DirBuilder::new();
        dirs.recursive(true);
        #[cfg(unix)]
        dirs.mode(0o700);
        dirs.create(parent)?;
        #[cfg(unix)]
        File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(parent)?
            .set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    let file = open_append(path)?;
    let size = file.metadata()?.len();
    if size > MAX_BYTES {
        drop(file);
        rotate(path)?;
        let file = open_append(path)?;
        let size = file.metadata()?.len();
        return Ok((file, size));
    }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn existing_logs_and_rotated_logs_are_private() {
        let dir = std::env::temp_dir().join(format!("streamdeck-log-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("host.log");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&path, b"log").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (file, _) = open(&path).unwrap();
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        let mut tee = Tee {
            path: Some(path.clone()),
            file: Some(file),
            written: MAX_BYTES + 1,
        };
        tee.maybe_rotate();
        assert_eq!(mode(&path.with_extension("old.log")), 0o600);
        assert_eq!(mode(&path), 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_symlinks_when_opening_and_rotating() {
        let dir =
            std::env::temp_dir().join(format!("streamdeck-log-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("target");
        std::fs::write(&target, b"untouched").unwrap();
        let path = dir.join("host.log");
        symlink(&target, &path).unwrap();
        assert!(open_append(&path).is_err());
        assert!(rotate(&path).is_err());
        std::fs::remove_file(&path).unwrap();

        let file = open_append(&path).unwrap();
        let old = path.with_extension("old.log");
        symlink(&target, &old).unwrap();
        let mut tee = Tee {
            path: Some(path.clone()),
            file: Some(file),
            written: MAX_BYTES + 1,
        };
        tee.maybe_rotate();
        assert!(path.is_file());
        assert_eq!(std::fs::read_link(old).unwrap(), target);
        assert_eq!(std::fs::read(target).unwrap(), b"untouched");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
