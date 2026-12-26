//! Shared filesystem helpers: directory-size walk and filesystem-capacity probe.
//!
//! The .git-skipping, hardlink-deduped walk lives here so guards, Manager, and
//! downstream crates (iso-code-mcp) all agree on what counts as "worktree bytes."

use std::{fs, path::Path};

#[cfg(windows)]
pub(crate) use dunce::canonicalize;
#[cfg(not(windows))]
pub(crate) use std::fs::canonicalize;

/// Sum allocated space under `roots`, skipping hidden descendants including `.git`.
/// Directory symlinks inside the roots are not traversed. Hardlinks are
/// deduplicated across roots by `(dev, ino)` on Unix.
/// Silently ignores missing roots so callers don't have to pre-filter.
pub fn dir_size_skipping_git<'a, I: IntoIterator<Item = &'a Path>>(roots: I) -> u64 {
    let mut total: u64 = 0;
    #[cfg(unix)]
    let mut seen_inodes: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();

    let mut pending: Vec<_> = roots
        .into_iter()
        .filter(|root| root.file_name().and_then(|name| name.to_str()) != Some(".git"))
        .map(|root| (root.to_path_buf(), true))
        .collect();
    while let Some((path, is_root)) = pending.pop() {
        let Ok(entry) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_link = entry.is_symlink();
        let metadata = if is_link {
            let Ok(target) = fs::metadata(&path) else {
                continue;
            };
            target
        } else {
            entry
        };
        if metadata.is_dir() && (is_root || !is_link) {
            if let Ok(children) = fs::read_dir(&path) {
                pending.extend(
                    children
                        .flatten()
                        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                        .map(|entry| (entry.path(), false)),
                );
            }
        } else if metadata.is_file() {
            #[cfg(unix)]
            let bytes = {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() > 1 && !seen_inodes.insert((metadata.dev(), metadata.ino())) {
                    continue;
                }
                metadata.blocks().saturating_mul(512)
            };
            #[cfg(windows)]
            let bytes = filesize::file_real_size_fast(&path, &metadata).unwrap_or(metadata.len());
            #[cfg(not(any(unix, windows)))]
            let bytes = metadata.len();
            total = total.saturating_add(bytes);
        }
    }
    total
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
