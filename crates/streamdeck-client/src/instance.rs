//! One client at a time on this device. Two read the same controller and take the PC's one stream from each other
//! every few seconds, for as long as both run.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

/// Held while this client runs. The system lets go of it when the process ends, however it ends.
#[derive(Debug)]
pub struct InstanceLock(#[allow(dead_code)] Option<File>);

/// Takes the lock at `path`, waiting up to `patience` for a client that is just closing. `None`: another one runs.
/// Where no lock can be made at all the client runs without one rather than not at all.
pub fn acquire(path: Option<&Path>, patience: Duration) -> Option<InstanceLock> {
    let Some(path) = path else { return Some(InstanceLock(None)) };
    let open = || -> anyhow::Result<File> {
        if let Some(dir) = path.parent() {
            crate::hosts::create_private_dir(dir)?;
        }
        Ok(File::options().create(true).truncate(false).write(true).open(path)?)
    };
    let file = match open() {
        Ok(file) => file,
        Err(e) => {
            log::warn!("Cannot check for another running client ({}: {e:#})", path.display());
            return Some(InstanceLock(None));
        }
    };
    let give_up = Instant::now() + patience;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(InstanceLock(Some(file))),
            Err(TryLockError::WouldBlock) if Instant::now() < give_up => std::thread::sleep(Duration::from_millis(50)),
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Error(e)) => {
                log::warn!("Cannot check for another running client ({}: {e})", path.display());
                return Some(InstanceLock(None));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_client_is_refused_until_the_first_ends() {
        let dir = std::env::temp_dir().join(format!("streamdeck-instance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("streamdeck").join("client.lock");
        let first = acquire(Some(&path), Duration::ZERO).expect("nobody else runs");
        assert!(acquire(Some(&path), Duration::from_millis(120)).is_none());
        // One that is just closing is waited for.
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(first);
        });
        assert!(acquire(Some(&path), Duration::from_secs(5)).is_some());
        closing.join().unwrap();
        // No place for a lock: run anyway.
        std::fs::write(dir.join("file"), "").unwrap();
        assert!(acquire(Some(&dir.join("file").join("client.lock")), Duration::ZERO).is_some());
        assert!(acquire(None, Duration::ZERO).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
