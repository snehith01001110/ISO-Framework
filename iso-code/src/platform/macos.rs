// macOS-specific platform code.
//
// Copy-on-write is handled by `reflink-copy` (clonefile(2) on APFS).
// Network-filesystem detection reads `statfs::f_fstypename`.

use std::io;
use std::path::Path;

/// Remove `.DS_Store` files below `root`.
///
/// Finder can create these files in any opened directory. They are unrelated
/// to repository contents, but `git worktree remove` treats them as untracked
/// files and refuses to remove the worktree. We attempt every matching file and
/// return the first removal/walk error after the pass so callers can warn while
/// still continuing their normal removal flow.
pub(crate) fn remove_ds_store_files(root: &Path) -> Result<usize, io::Error> {
    let mut removed = 0usize;
    let mut first_error: Option<io::Error> = None;

    for entry in jwalk::WalkDir::new(root).skip_hidden(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(io::Error::other(err.to_string()));
                }
                continue;
            }
        };

        if entry.file_name().to_string_lossy() != ".DS_Store" {
            continue;
        }

        match std::fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }

    match first_error {
        Some(err) => Err(err),
        None => Ok(removed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn remove_ds_store_files_removes_root_and_nested_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let nested = dir.path().join("src/deep");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.path().join(".DS_Store"), b"finder").unwrap();
        std::fs::write(nested.join(".DS_Store"), b"finder").unwrap();
        std::fs::write(nested.join("real.txt"), b"keep").unwrap();

        let removed = remove_ds_store_files(dir.path()).unwrap();

        assert_eq!(removed, 2);
        assert!(!dir.path().join(".DS_Store").exists());
        assert!(!nested.join(".DS_Store").exists());
        assert!(nested.join("real.txt").exists());
    }

    #[test]
    fn remove_ds_store_files_reports_permission_errors_after_attempting_pass() {
        let dir = tempfile::TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join(".DS_Store"), b"finder").unwrap();
        std::fs::write(dir.path().join(".DS_Store"), b"finder").unwrap();

        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(&locked, perms).unwrap();

        let result = remove_ds_store_files(dir.path());

        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&locked, perms).unwrap();

        assert!(result.is_err());
        assert!(
            !dir.path().join(".DS_Store").exists(),
            "cleanup should keep removing other files after one failure"
        );
    }
}
