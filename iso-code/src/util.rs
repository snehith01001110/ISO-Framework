//! Shared filesystem helpers: directory-size walk and filesystem-capacity probe.
//!
//! The .git-skipping, hardlink-deduped walk lives here so guards, Manager, and
//! downstream crates (iso-code-mcp) all agree on what counts as "worktree bytes."

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex, MutexGuard},
};

#[cfg(windows)]
pub(crate) use dunce::canonicalize;
#[cfg(not(windows))]
pub(crate) use std::fs::canonicalize;

/// Threads that read folders for [`dir_size_skipping_git`].
const WALKERS: usize = 4;

/// The folders still to read, and how many are being read now.
struct Pending {
    folders: Vec<PathBuf>,
    reading: usize,
}

/// One folder being read. Dropped also by a walker that panics, so the others end.
struct Reading<'a>(&'a Mutex<Pending>, &'a Condvar);
impl Drop for Reading<'_> {
    fn drop(&mut self) {
        locked(self.0).reading -= 1;
        self.1.notify_all();
    }
}

/// Sum allocated space under `roots`, skipping hidden descendants including `.git`.
/// Directory symlinks inside the roots are not traversed. Hardlinks are
/// deduplicated across roots by `(dev, ino)` on Unix.
/// Silently ignores missing roots so callers don't have to pre-filter.
pub fn dir_size_skipping_git<'a, I: IntoIterator<Item = &'a Path>>(roots: I) -> u64 {
    let seen = Mutex::new(HashSet::new());
    let mut total: u64 = 0;
    let mut folders = Vec::new();
    for root in roots {
        if root.file_name().and_then(|name| name.to_str()) == Some(".git") {
            continue;
        }
        match fs::metadata(root) {
            Ok(metadata) if metadata.is_dir() => folders.push(root.to_path_buf()),
            Ok(metadata) => total = total.saturating_add(file_size(root, &metadata, &seen)),
            Err(_) => {}
        }
    }
    let pending = Mutex::new(Pending {
        folders,
        reading: 0,
    });
    let changed = Condvar::new();
    std::thread::scope(|scope| {
        let walkers: Vec<_> = (0..WALKERS)
            .map(|_| scope.spawn(|| walk(&pending, &changed, &seen)))
            .collect();
        for walker in walkers {
            match walker.join() {
                Ok(bytes) => total = total.saturating_add(bytes),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    total
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One walker: reads folders until none is left and no other walker can add one.
fn walk(pending: &Mutex<Pending>, changed: &Condvar, seen: &Mutex<HashSet<(u64, u64)>>) -> u64 {
    let mut total: u64 = 0;
    loop {
        let folder = {
            let mut state = locked(pending);
            loop {
                if let Some(folder) = state.folders.pop() {
                    state.reading += 1;
                    break folder;
                }
                if state.reading == 0 {
                    return total;
                }
                state = changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let _reading = Reading(pending, changed);
        let mut inner = Vec::new();
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                inner.push(path);
                continue;
            }
            let metadata = if kind.is_symlink() {
                fs::metadata(&path)
            } else {
                entry.metadata()
            };
            if let Ok(metadata) = metadata {
                total = total.saturating_add(file_size(&path, &metadata, seen));
            }
        }
        locked(pending).folders.extend(inner);
    }
}

/// A regular file's allocated bytes; 0 for anything else, or a hardlink already counted.
#[cfg_attr(unix, allow(unused_variables))]
fn file_size(path: &Path, metadata: &fs::Metadata, seen: &Mutex<HashSet<(u64, u64)>>) -> u64 {
    if !metadata.is_file() {
        return 0;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 && !locked(seen).insert((metadata.dev(), metadata.ino())) {
            return 0;
        }
        metadata.blocks().saturating_mul(512)
    }
    #[cfg(windows)]
    {
        filesize::file_real_size_fast(path, metadata).unwrap_or(metadata.len())
    }
    #[cfg(not(any(unix, windows)))]
    {
        metadata.len()
    }
}

/// Return the total capacity in bytes of the filesystem hosting `path`.
/// Returns `None` when the filesystem cannot be queried.
pub fn filesystem_capacity_bytes(path: &Path) -> Option<u64> {
    filesystem_space(path).map(|space| space.total)
}

pub(crate) struct FilesystemSpace {
    pub(crate) total: u64,
    pub(crate) available: u64,
}

#[cfg(unix)]
pub(crate) fn filesystem_space(path: &Path) -> Option<FilesystemSpace> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    // A prospective worktree may not have a parent directory yet. Its nearest
    // existing ancestor is on the filesystem that Git will create it on.
    let probe = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .or_else(|| path.is_relative().then(|| Path::new(".")))?;
    let probe = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stats = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: probe is NUL-terminated and statvfs initializes stats on success.
    if unsafe { libc::statvfs(probe.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    let stats = unsafe { stats.assume_init() };
    let block_size = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    let bytes =
        |blocks| u64::try_from(u128::from(blocks) * u128::from(block_size)).unwrap_or(u64::MAX);
    Some(FilesystemSpace {
        total: bytes(stats.f_blocks),
        available: bytes(stats.f_bavail),
    })
}

#[cfg(not(unix))]
pub(crate) fn filesystem_space(path: &Path) -> Option<FilesystemSpace> {
    use sysinfo::Disks;

    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(Path::new("/")).to_path_buf()
    };

    let disks = Disks::new_with_refreshed_list();
    let mut best: Option<(&sysinfo::Disk, usize)> = None;
    for disk in disks.list() {
        let mount = disk.mount_point();
        if probe.starts_with(mount) {
            let len = mount.as_os_str().len();
            if best.map_or(true, |(_, cur)| len > cur) {
                best = Some((disk, len));
            }
        }
    }
    best.map(|(disk, _)| FilesystemSpace {
        total: disk.total_space(),
        available: disk.available_space(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn dir_size_skips_git_dir() {
        // Scope the check at the .git exclusion, not absolute byte counts —
        // filesystems like APFS/ext4 round small-file block sizes up (a 5-byte
        // file reports as 4KB on-disk), so we assert ordering rather than
        // equality.
        let dir = TempDir::new().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir_all(&git).unwrap();
        // A large blob under .git that would dominate the total if not skipped.
        std::fs::write(git.join("HEAD"), vec![0u8; 100_000]).unwrap();
        std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();

        let size = dir_size_skipping_git([dir.path()].iter().copied());
        assert!(
            size < 100_000,
            "size {size} must exclude the 100KB blob under .git"
        );
        assert!(size > 0, "size must count a.txt");
    }

    #[test]
    fn dir_size_missing_root_is_zero() {
        let p = std::path::Path::new("/tmp/definitely-not-here-xyz-1234567890");
        let size = dir_size_skipping_git([p].iter().copied());
        assert_eq!(size, 0);
    }

    #[cfg(unix)]
    #[test]
    fn dir_size_counts_allocated_blocks_once_without_following_directory_links() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let file = dir.path().join("visible");
        fs::write(&file, vec![1; 8192]).unwrap();
        fs::hard_link(&file, dir.path().join("hardlink")).unwrap();
        fs::write(dir.path().join(".hidden"), vec![2; 16384]).unwrap();
        fs::write(outside.path().join("external"), vec![3; 16384]).unwrap();
        symlink(outside.path(), dir.path().join("external-link")).unwrap();

        let expected = fs::metadata(&file).unwrap().blocks() * 512;
        assert_eq!(
            dir_size_skipping_git([dir.path(), file.as_path()]),
            expected
        );
    }

    #[test]
    fn dir_size_adds_up_many_nested_folders() {
        let dir = TempDir::new().unwrap();
        let mut expected = 0;
        for a in 0..12 {
            for b in 0..12 {
                let folder = dir.path().join(format!("{a}/{b}/deep/er"));
                fs::create_dir_all(&folder).unwrap();
                let file = folder.join("file");
                fs::write(&file, vec![1; 1000 * (b + 1)]).unwrap();
                expected += dir_size_skipping_git([file.as_path()]);
            }
        }
        assert!(expected > 0);
        for _ in 0..20 {
            assert_eq!(dir_size_skipping_git([dir.path()]), expected);
        }
    }

    #[test]
    fn filesystem_capacity_is_some_for_tmp() {
        let cap = filesystem_capacity_bytes(std::env::temp_dir().as_path());
        assert!(cap.is_some_and(|c| c > 0), "expected positive capacity");
    }

    #[cfg(unix)]
    #[test]
    fn filesystem_of_a_prospective_worktree_uses_its_existing_ancestor() {
        let dir = TempDir::new().unwrap();
        let existing = filesystem_space(dir.path()).unwrap();
        let prospective = filesystem_space(&dir.path().join("uncreated/worktree")).unwrap();
        assert_eq!(existing.total, prospective.total);
        assert!(prospective.available <= prospective.total);
    }
}
