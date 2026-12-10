//! Keeps the encoder's pictures in video memory.
//!
//! When a game wants more than the card has, the driver moves somebody's buffers to system memory. Desktops that
//! shield the foreground game from that (CachyOS does) leave the programs in the background to be picked first, and
//! the host is one of them: the encoder then stands still for up to half a second. Asking for the same shield needs no
//! privileges, only a kernel with the `dmem` cgroup controller.

use std::fs;
use std::path::{Path, PathBuf};

/// More than the host ever uses. Only memory in use is protected, so this takes nothing away from the game.
const PROTECT_BYTES: u64 = 512 << 20;

/// Raises the protection of the cgroup we run in, and of its parents up to the slice they belong to, because a child
/// is protected no better than its parent. Returns whether anything had to be changed: the desktop may take it back
/// when a terminal we were started from loses the focus, so this is to be repeated.
pub fn protect() -> bool {
    let Some(own) = fs::read_to_string("/proc/self/cgroup").ok().as_deref().and_then(own_cgroup) else {
        return false;
    };
    let mut changed = false;
    for dir in own.ancestors().take_while(|d| !is_slice(d)) {
        changed |= raise(&dir.join("dmem.low"), PROTECT_BYTES);
    }
    changed
}

fn own_cgroup(proc_self_cgroup: &str) -> Option<PathBuf> {
    let path = proc_self_cgroup.lines().find_map(|l| l.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

/// Slices are shared with other programs; the file system root has no name at all.
fn is_slice(dir: &Path) -> bool {
    dir == Path::new("/sys/fs/cgroup") || dir.extension().is_none_or(|e| e == "slice")
}

/// The file has one `<memory region> <bytes>` line per region and takes them one at a time.
fn raise(file: &Path, bytes: u64) -> bool {
    let Ok(limits) = fs::read_to_string(file) else { return false };
    let mut changed = false;
    for line in limits.lines() {
        if let Some((region, current)) = line.rsplit_once(' ')
            && current.parse::<u64>().is_ok_and(|c| c < bytes)
        {
            changed |= fs::write(file, format!("{region} {bytes}\n")).is_ok();
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touches_our_own_groups_but_no_slice() {
        let groups = |cgroup: &str| {
            let own = own_cgroup(cgroup).unwrap();
            own.ancestors().take_while(|d| !is_slice(d)).map(|d| d.to_string_lossy().into_owned()).collect::<Vec<_>>()
        };
        let app = "/sys/fs/cgroup/user.slice/user@1000.service/app.slice";
        assert_eq!(
            groups("1:net_cls:/\n0::/user.slice/user@1000.service/app.slice/deckstream-host.service\n"),
            [format!("{app}/deckstream-host.service")]
        );
        assert_eq!(
            groups("0::/user.slice/user@1000.service/app.slice/app-konsole-12.scope/tab(34).scope\n"),
            [format!("{app}/app-konsole-12.scope/tab(34).scope"), format!("{app}/app-konsole-12.scope")]
        );
        assert!(groups("0::/\n").is_empty());
    }

    #[test]
    fn only_ever_raises() {
        let file = std::env::temp_dir().join(format!("deckstream-dmem-{}", std::process::id()));
        fs::write(&file, "drm/0000:03:00.0/vram 0\n").unwrap();
        assert!(raise(&file, 512));
        assert_eq!(fs::read_to_string(&file).unwrap(), "drm/0000:03:00.0/vram 512\n");
        assert!(!raise(&file, 512));
        fs::write(&file, "drm/0000:03:00.0/vram max\n").unwrap();
        assert!(!raise(&file, 512));
        fs::remove_file(&file).unwrap();
        assert!(!raise(&file, 512));
    }
}
