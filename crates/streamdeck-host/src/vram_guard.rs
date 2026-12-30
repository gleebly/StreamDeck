//! Keeps the encoder's pictures in video memory.
//!
//! When a game wants more than the card has, the driver moves somebody's buffers to system memory. Desktops that
//! shield the foreground game from that (CachyOS does) leave the programs in the background to be picked first, and
//! the host is one of them: the encoder then stands still for up to half a second. Asking for the same shield requires write
//! access to the kernel dmem controller.

use std::fs;
use std::path::{Path, PathBuf};

/// More than the host ever uses. Only memory in use is protected, so this takes nothing away from the game.
const PROTECT_BYTES: u64 = 512 << 20;

#[derive(Debug, PartialEq)]
enum Outcome {
    AlreadyProtected,
    Raised,
    PermissionDenied,
    Unavailable,
    Unreadable,
}

fn classify(error: std::io::Error) -> Outcome {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => Outcome::PermissionDenied,
        std::io::ErrorKind::NotFound => Outcome::Unavailable,
        _ => Outcome::Unreadable,
    }
}

struct Change {
    path: PathBuf,
    region: String,
    previous: u64,
    written: u64,
}

#[derive(Default)]
struct Protection {
    changes: Vec<Change>,
    warned: bool,
}

// Serialize the reporting thread's refresh with shutdown. Once the host exits,
// a late report must never start another round of writes.
static ACTIVE: std::sync::Mutex<Option<Protection>> = std::sync::Mutex::new(None);

#[must_use]
pub struct VramGuard<'a>(&'a std::sync::Mutex<Option<Protection>>);

pub fn protect() -> VramGuard<'static> {
    let guard = VramGuard(&ACTIVE);
    *ACTIVE.lock().unwrap() = Some(Protection::default());
    refresh();
    guard
}

pub fn refresh() {
    let mut active = ACTIVE.lock().unwrap();
    let Some(state) = active.as_mut() else { return };
    match fs::read_to_string("/proc/self/cgroup") {
        Ok(groups) => match own_cgroup(&groups) {
            Some(own) => state.apply(&own),
            None => state.report(Path::new("/proc/self/cgroup"), Outcome::Unavailable),
        },
        Err(error) => state.report(Path::new("/proc/self/cgroup"), classify(error)),
    }
}

impl Protection {
    fn apply(&mut self, own: &Path) {
        for dir in own.ancestors().take_while(|d| !is_slice(d)) {
            let file = dir.join("dmem.low");
            match fs::read_to_string(&file) {
                Ok(limits) if !limits.trim().is_empty() => {
                    for line in limits.lines() {
                        let outcome = self.raise(&file, line, PROTECT_BYTES);
                        self.report(&file, outcome);
                    }
                }
                Ok(_) => self.report(&file, Outcome::Unavailable),
                Err(error) => self.report(&file, classify(error)),
            }
        }
    }

    fn report(&mut self, file: &Path, outcome: Outcome) {
        match outcome {
            Outcome::PermissionDenied if !self.warned => {
                self.warned = true;
                log::warn!("VRAM protection permission denied at {}", file.display());
            }
            Outcome::Raised => log::info!("Raised VRAM protection at {}", file.display()),
            Outcome::Unavailable | Outcome::Unreadable => {
                log::debug!("VRAM protection {outcome:?} at {}", file.display())
            }
            _ => {}
        }
    }

    // The controller accepts one region per write.
    fn raise(&mut self, file: &Path, line: &str, bytes: u64) -> Outcome {
        let Some((region, value)) = line.rsplit_once(' ') else {
            return Outcome::Unreadable;
        };
        if value == "max" {
            return Outcome::AlreadyProtected;
        }
        let Ok(previous) = value.parse::<u64>() else {
            return Outcome::Unreadable;
        };
        if previous >= bytes {
            return Outcome::AlreadyProtected;
        }
        if let Err(error) = fs::write(file, format!("{region} {bytes}\n")) {
            return classify(error);
        }
        // A desktop policy may reset a region between reports. Restore its latest baseline.
        self.changes
            .retain(|c| c.path != file || c.region != region);
        self.changes.push(Change {
            path: file.into(),
            region: region.into(),
            previous,
            written: bytes,
        });
        Outcome::Raised
    }
}

impl Drop for VramGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = active.take() else { return };
        for change in state.changes.into_iter().rev() {
            let Change {
                path,
                region,
                previous,
                written,
            } = change;
            let expected = format!("{region} {written}");
            if let Ok(current) = fs::read_to_string(&path)
                && current.lines().any(|line| line == expected)
                && let Err(error) = fs::write(&path, format!("{region} {previous}\n"))
            {
                log::warn!("Failed to restore {}: {error}", path.display());
            }
        }
    }
}

fn own_cgroup(proc_self_cgroup: &str) -> Option<PathBuf> {
    let path = proc_self_cgroup
        .lines()
        .find_map(|l| l.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

/// Slices are shared with other programs; the file system root has no name at all.
fn is_slice(dir: &Path) -> bool {
    dir == Path::new("/sys/fs/cgroup") || dir.extension().is_none_or(|e| e == "slice")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touches_our_own_groups_but_no_slice() {
        let groups = |cgroup: &str| {
            let own = own_cgroup(cgroup).unwrap();
            own.ancestors()
                .take_while(|d| !is_slice(d))
                .map(|d| d.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let app = "/sys/fs/cgroup/user.slice/user@1000.service/app.slice";
        assert_eq!(
            groups(
                "1:net_cls:/\n0::/user.slice/user@1000.service/app.slice/streamdeck-host.service\n"
            ),
            [format!("{app}/streamdeck-host.service")]
        );
        assert_eq!(
            groups(
                "0::/user.slice/user@1000.service/app.slice/app-konsole-12.scope/tab(34).scope\n"
            ),
            [
                format!("{app}/app-konsole-12.scope/tab(34).scope"),
                format!("{app}/app-konsole-12.scope")
            ]
        );
        assert!(groups("0::/\n").is_empty());
    }

    fn mock(name: &str, initial: &str, check: impl FnOnce(&Path, VramGuard<'_>)) {
        let root =
            std::env::temp_dir().join(format!("streamdeck-{}-{name}.slice", std::process::id()));
        let own = root.join("parent.scope/host.scope");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(&own).unwrap();
        let file = own.join("dmem.low");
        fs::write(&file, initial).unwrap();
        let mut state = Protection::default();
        state.apply(&own);
        let active = std::sync::Mutex::new(Some(state));
        check(&file, VramGuard(&active));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sufficient_limits_are_untouched() {
        mock("high", "gpu 999999999\nother max\n", |file, guard| {
            assert!(guard.0.lock().unwrap().as_ref().unwrap().changes.is_empty());
            assert_eq!(
                fs::read_to_string(file).unwrap(),
                "gpu 999999999\nother max\n"
            );
        });
    }

    #[test]
    fn restores_on_drop() {
        mock("restore", "gpu 123\n", |file, guard| {
            assert_eq!(
                fs::read_to_string(file).unwrap(),
                format!("gpu {PROTECT_BYTES}\n")
            );
            drop(guard);
            assert_eq!(fs::read_to_string(file).unwrap(), "gpu 123\n");
        });
    }

    #[test]
    fn preserves_external_change() {
        mock("external", "gpu 0\n", |file, guard| {
            fs::write(file, "gpu 42\n").unwrap();
            drop(guard);
            assert_eq!(fs::read_to_string(file).unwrap(), "gpu 42\n");
        });
    }

    #[test]
    fn restores_partial_success_with_unavailable_parent() {
        mock("partial", "gpu 7\n", |file, guard| {
            let parent = file.parent().unwrap().parent().unwrap().join("dmem.low");
            assert!(!parent.exists());
            assert_eq!(guard.0.lock().unwrap().as_ref().unwrap().changes.len(), 1);
            drop(guard);
            assert_eq!(fs::read_to_string(file).unwrap(), "gpu 7\n");
        });
    }

    #[test]
    fn denied_parent_does_not_prevent_child_restore() {
        use std::os::unix::fs::PermissionsExt;
        mock("denied", "gpu 9\n", |file, guard| {
            let own = file.parent().unwrap();
            let parent = own.parent().unwrap().join("dmem.low");
            fs::write(&parent, "gpu 5\n").unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o444)).unwrap();
            // Privileged test runners may bypass the read-only mode.
            let denied = fs::OpenOptions::new().write(true).open(&parent).is_err();
            {
                let mut active = guard.0.lock().unwrap();
                let state = active.as_mut().unwrap();
                state.apply(own);
                assert_eq!(state.warned, denied);
                if denied {
                    assert_eq!(
                        state.raise(&parent, "gpu 5", PROTECT_BYTES),
                        Outcome::PermissionDenied
                    );
                }
            }
            drop(guard);
            assert_eq!(fs::read_to_string(file).unwrap(), "gpu 9\n");
            assert_eq!(fs::read_to_string(parent).unwrap(), "gpu 5\n");
        });
    }

    #[test]
    fn classifies_permission_denied_even_when_testing_as_root() {
        assert_eq!(
            classify(std::io::ErrorKind::PermissionDenied.into()),
            Outcome::PermissionDenied
        );
    }
}
