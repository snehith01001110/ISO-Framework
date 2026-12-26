//! Owned worktrees: a profile where the embedding application records who owns
//! each worktree and every change is checked against that record. Bounded state
//! storage; no sweep, setup or deletion. The caller holds the registered common
//! repository operation lock first.
//!
//! The on-disk names are the conventions of the first embedding application
//! (Atlas) and are fixed, because existing repositories already hold them:
//! state lives in `<git common dir>/atlas-iso`, the common operation lock is
//! `<git common dir>/atlas-operation.lock`, the owner record is stored under
//! [`OWNER_KEY`] (`atlas_owner`), a worktree lives at
//! `<data>/workspaces/<session id>` on branch `atlas/<session id>`, its Git lock
//! reason is `Atlas workspace: retain until explicitly reviewed`, and its
//! creator name is `Atlas`.
use crate::{error::WorktreeError, state::StateV2};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::CString,
    fs::{self, File},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::MetadataExt,
        io::{AsRawFd, FromRawFd},
    },
    path::{Component, Path, PathBuf},
};

pub const STATE_LIMIT: usize = 1024 * 1024;
pub const OWNER_KEY: &str = "atlas_owner";
fn invalid(reason: impl Into<String>) -> WorktreeError {
    WorktreeError::StateCorrupted {
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    fn fixture() -> (tempfile::TempDir, OwnerIntent) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let common = repo.join(".git");
        let data = root.join("data");
        fs::create_dir_all(&common).unwrap();
        fs::create_dir_all(data.join("workspaces")).unwrap();
        let owner = OwnerIntent::capture(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
            &data,
            &repo,
            &common,
        )
        .unwrap();
        (tmp, owner)
    }
    #[test]
    fn a_disk_check_serves_only_the_worktree_it_was_made_for() {
        let (tmp, owner) = fixture();
        let git = |arguments: &[&str]| {
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(&owner.root.path)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(arguments)
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        let other = OwnerIntent::capture(
            &uuid::Uuid::new_v4().to_string(),
            &owner.project_id,
            &tmp.path().canonicalize().unwrap().join("data"),
            &owner.root.path,
            &owner.common.path,
        )
        .unwrap();
        let checked = crate::Manager::check_owned_disk(&owner).unwrap();
        assert!(!owner.common.path.join("atlas-iso").exists());
        assert!(crate::Manager::create_owned_checked(other.clone(), checked).is_err());
        assert!(!other.path.exists());
        let checked = crate::Manager::check_owned_disk(&owner).unwrap();
        let (handle, _) = crate::Manager::create_owned_checked(owner.clone(), checked).unwrap();
        assert_eq!(handle.path, owner.path);
        assert!(owner.path.join(".git").exists());
    }
    #[test]
    fn a_disk_check_counts_what_was_written_since() {
        let (_tmp, owner) = fixture();
        let space = |available| crate::util::FilesystemSpace {
            total: 1000,
            available,
        };
        let checked = DiskChecked::new(&owner, 600, Some(400));
        assert!(checked.still_within(Some(&space(400)), 90));
        assert!(
            checked.still_within(Some(&space(500)), 90),
            "space came free"
        );
        assert!(checked.still_within(Some(&space(100)), 90));
        assert!(
            !checked.still_within(Some(&space(99)), 90),
            "301 written since"
        );
        assert!(!checked.still_within(None, 90));
        assert!(!DiskChecked::new(&owner, 0, None).still_within(Some(&space(400)), 90));
    }
    fn owned_entry(
        intent: &OwnerIntent,
        state: crate::types::WorktreeState,
    ) -> crate::state::ActiveWorktreeEntry {
        let mut stored = intent.clone();
        stored
            .extra
            .insert("created_detail".into(), serde_json::json!(1));
        let record = OwnerRecord {
            intent: stored,
            base_commit: "a".repeat(40),
        };
        let now = crate::timestamp::now();
        crate::state::ActiveWorktreeEntry {
            path: intent.path.to_string_lossy().into_owned(),
            branch: intent.branch.clone(),
            base_commit: record.base_commit.clone(),
            state,
            created_at: now,
            last_activity: Some(now),
            creator_pid: 1,
            creator_name: "Atlas".into(),
            session_uuid: intent.session_id.clone(),
            adapter: None,
            setup_complete: false,
            port: None,
            extra: HashMap::from([(OWNER_KEY.into(), serde_json::to_value(&record).unwrap())]),
        }
    }
    #[test]
    fn forget_owned_drops_this_owners_entry_in_any_state_once_its_folder_is_gone() {
        use crate::types::WorktreeState;
        for state in [WorktreeState::Locked, WorktreeState::Creating] {
            let (_tmp, owner) = fixture();
            // No state home yet: nothing to forget, and none is created.
            assert!(!forget_owned(&owner, || Ok(())).unwrap());
            assert!(!owner.common.path.join("atlas-iso").exists());
            let store = Store::open(&owner).unwrap();
            let other = OwnerIntent::capture(
                &uuid::Uuid::new_v4().to_string(),
                &owner.project_id,
                &owner.data.path,
                &owner.root.path,
                &owner.common.path,
            )
            .unwrap();
            store
                .update(|s| {
                    for intent in [&owner, &other] {
                        s.active_worktrees
                            .insert(intent.branch.clone(), owned_entry(intent, state.clone()));
                    }
                    Ok(())
                })
                .unwrap();
            // Anything at the workspace's path keeps the entry.
            fs::create_dir(&owner.path).unwrap();
            assert!(forget_owned(&owner, || Ok(())).is_err());
            assert_eq!(store.read().unwrap().active_worktrees.len(), 2);
            fs::remove_dir(&owner.path).unwrap();
            // A failing caller check keeps it too.
            assert!(forget_owned(&owner, || Err(invalid("lock lost"))).is_err());
            assert_eq!(store.read().unwrap().active_worktrees.len(), 2);
            assert!(forget_owned(&owner, || Ok(())).unwrap());
            let left = store.read().unwrap().active_worktrees;
            assert_eq!(left.keys().collect::<Vec<_>>(), vec![&other.branch]);
            // Repeating it changes nothing.
            assert!(!forget_owned(&owner, || Ok(())).unwrap());
            assert_eq!(store.read().unwrap().active_worktrees.len(), 1);
        }
    }
    #[test]
    fn forget_owned_refuses_an_entry_of_another_owner() {
        let (_tmp, owner) = fixture();
        let store = Store::open(&owner).unwrap();
        // The same branch name, recorded by a Noon with another data folder.
        let elsewhere = owner.data.path.parent().unwrap().join("other-data");
        fs::create_dir_all(elsewhere.join("workspaces")).unwrap();
        let mut foreign = owner.clone();
        foreign.data = DirectoryIdentity::capture(&elsewhere).unwrap();
        foreign.path = elsewhere.join("workspaces").join(&owner.session_id);
        let entry = owned_entry(&foreign, crate::types::WorktreeState::Locked);
        store
            .update(|s| {
                s.active_worktrees.insert(owner.branch.clone(), entry);
                Ok(())
            })
            .unwrap();
        assert!(forget_owned(&owner, || Ok(())).is_err());
        assert_eq!(store.read().unwrap().active_worktrees.len(), 1);
        // An entry with no owner record at all is not this owner's either.
        store
            .update(|s| {
                s.active_worktrees
                    .get_mut(&owner.branch)
                    .unwrap()
                    .extra
                    .remove(OWNER_KEY);
                Ok(())
            })
            .unwrap();
        assert!(forget_owned(&owner, || Ok(())).is_err());
        assert_eq!(store.read().unwrap().active_worktrees.len(), 1);
    }
    #[test]
    fn owner_roundtrip_preserves_unknown_fields_and_legacy_separation() {
        let (_tmp, mut intent) = fixture();
        intent
            .extra
            .insert("future_detail".into(), serde_json::json!({"opaque":7}));
        let record = OwnerRecord {
            intent,
            base_commit: "a".repeat(40),
        };
        let bytes = serde_json::to_vec(&record).unwrap();
        let decoded: OwnerRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, record);
        decoded.validate_metadata().unwrap();
    }
    #[test]
    fn corrupt_future_oversized_and_unknown_lifecycle_bytes_are_retained() {
        let (_tmp, owner) = fixture();
        let store = Store::open(&owner).unwrap();
        let path = store.home.path.join("state.json");
        let mut future_state = serde_json::to_value(StateV2::new_empty(
            crate::state::compute_repo_id(&owner.root.path),
        ))
        .unwrap();
        future_state["active_worktrees"] = serde_json::json!({"unknown":{"state":"FutureLive"}});
        for bytes in [
            b"broken".to_vec(),
            br#"{"schema_version":99}"#.to_vec(),
            vec![b' '; STATE_LIMIT + 1],
            serde_json::to_vec(&future_state).unwrap(),
        ] {
            fs::write(&path, &bytes).unwrap();
            assert!(store.update(|_| Ok(())).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
    #[test]
    fn state_symlink_and_hardlink_never_touch_target() {
        let (_tmp, owner) = fixture();
        let store = Store::open(&owner).unwrap();
        let external = owner.data.path.join("external");
        fs::write(&external, b"sentinel").unwrap();
        let path = store.home.path.join("state.json");
        symlink(&external, &path).unwrap();
        assert!(store.read().is_err());
        assert_eq!(fs::read(&external).unwrap(), b"sentinel");
        fs::remove_file(&path).unwrap();
        fs::hard_link(&external, &path).unwrap();
        assert!(store.read().is_err());
        assert_eq!(fs::read(&external).unwrap(), b"sentinel");
    }
    #[test]
    fn invalid_shapes_versions_and_map_types_never_initialize_empty_state() {
        let (_tmp, owner) = fixture();
        let store = Store::open(&owner).unwrap();
        let path = store.home.path.join("state.json");
        for value in [
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!({"unknown":1}),
            serde_json::json!({"schema_version":"99"}),
            serde_json::json!({"version":1,"worktrees":"invalid"}),
            serde_json::json!({"schema_version":2,"version":1,"active_worktrees":{}}),
        ] {
            let bytes = serde_json::to_vec(&value).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(store.update(|_| Ok(())).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
    #[test]
    fn home_temp_and_lock_symlinks_refuse_without_external_write() {
        let (_tmp, owner) = fixture();
        let external = owner.data.path.join("external");
        fs::create_dir(&external).unwrap();
        let home = owner.common.path.join("atlas-iso");
        symlink(&external, &home).unwrap();
        assert!(Store::open(&owner).is_err());
        assert_eq!(fs::read_dir(&external).unwrap().count(), 0);
        fs::remove_file(&home).unwrap();
        let store = Store::open(&owner).unwrap();
        let sentinel = external.join("sentinel");
        fs::write(&sentinel, b"unchanged").unwrap();
        let temp = home.join("state.json.tmp");
        symlink(&sentinel, &temp).unwrap();
        assert!(store.update(|_| Ok(())).is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"unchanged");
        fs::remove_file(&temp).unwrap();
        let lock = home.join("state.lock");
        fs::remove_file(&lock).unwrap();
        symlink(&sentinel, &lock).unwrap();
        assert!(store.update(|_| Ok(())).is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"unchanged");
    }
    #[test]
    fn directory_replacement_never_recaptures_or_recreates() {
        let (_tmp, owner) = fixture();
        let store = Store::open(&owner).unwrap();
        let retained = owner.common.path.join("retained-state");
        fs::rename(&store.home.path, &retained).unwrap();
        fs::create_dir(&store.home.path).unwrap();
        assert!(store.update(|_| Ok(())).is_err());
        assert_eq!(fs::read_dir(&store.home.path).unwrap().count(), 0);
        fs::rename(&owner.root.path, owner.data.path.join("retained-repo")).unwrap();
        assert!(store.update(|_| Ok(())).is_err());
        assert!(!owner.root.path.exists());
    }
    #[test]
    fn valid_state_replaced_during_update_is_not_overwritten() {
        let (_tmp, owner) = fixture();
        let store = Store::open(&owner).unwrap();
        store
            .update(|s| {
                s.extra.insert("initial".into(), serde_json::json!(1));
                Ok(())
            })
            .unwrap();
        let path = store.home.path.join("state.json");
        let mut replacement = StateV2::new_empty("replacement".into());
        replacement
            .extra
            .insert("retain".into(), serde_json::json!(7));
        let bytes = serde_json::to_vec(&replacement).unwrap();
        assert!(store
            .update(|s| {
                fs::rename(&path, path.with_extension("retained")).unwrap();
                fs::write(&path, &bytes).unwrap();
                s.extra
                    .insert("would_overwrite".into(), serde_json::json!(true));
                Ok(())
            })
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    #[test]
    fn read_modify_write_preserves_unknown_fields_without_sweeps() {
        let (_tmp, owner) = fixture();
        let store = Store::open(&owner).unwrap();
        store
            .update(|s| {
                s.extra
                    .insert("future".into(), serde_json::json!({"nested":[1,2]}));
                Ok(())
            })
            .unwrap();
        store
            .update(|s| {
                s.extra.insert("new".into(), serde_json::json!(true));
                Ok(())
            })
            .unwrap();
        let state = store.read().unwrap();
        assert_eq!(state.extra["future"], serde_json::json!({"nested":[1,2]}));
        assert_eq!(state.extra["new"], true);
    }

    fn locked_fixture() -> (
        tempfile::TempDir,
        OwnerRecord,
        crate::state::ActiveWorktreeEntry,
        Store,
        crate::lock::StateLock,
    ) {
        let (tmp, intent) = fixture();
        let owner = OwnerRecord {
            intent,
            base_commit: "a".repeat(40),
        };
        let mut extra = HashMap::new();
        extra.insert(OWNER_KEY.into(), serde_json::to_value(&owner).unwrap());
        extra.insert("future_entry".into(), serde_json::json!({"keep":7}));
        let entry = crate::state::ActiveWorktreeEntry {
            path: owner.intent.path.to_string_lossy().into_owned(),
            branch: owner.intent.branch.clone(),
            base_commit: owner.base_commit.clone(),
            state: crate::types::WorktreeState::Locked,
            created_at: crate::timestamp::now(),
            last_activity: None,
            creator_pid: std::process::id(),
            creator_name: "owned fixture".into(),
            session_uuid: uuid::Uuid::new_v4().to_string(),
            adapter: None,
            setup_complete: false,
            port: None,
            extra,
        };
        let store = Store::open(&owner.intent).unwrap();
        store
            .update(|state| {
                state
                    .active_worktrees
                    .insert(entry.branch.clone(), entry.clone());
                state
                    .extra
                    .insert("future_state".into(), serde_json::json!(9));
                Ok(())
            })
            .unwrap();
        let common_lock = owner.intent.common.path.join("atlas-operation.lock");
        fs::write(&common_lock, b"").unwrap();
        let common =
            crate::lock::StateLock::acquire_existing_checked(&common_lock, 100, || Ok(())).unwrap();
        (tmp, owner, entry, store, common)
    }

    #[test]
    fn locked_recording_holds_both_locks_and_preserves_full_iso_state() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let path = store.home.path.join("state.json");
        let before = fs::read(&path).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        let answer = with_owned_locked_checked(
            &owner,
            &entry,
            || Ok(()),
            |pinned| {
                for path in [
                    owner.intent.common.path.join("atlas-operation.lock"),
                    store.home.path.join("state.lock"),
                ] {
                    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
                    assert_eq!(
                        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                        -1
                    );
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::EWOULDBLOCK)
                    );
                }
                pinned()?;
                Ok("original intent recorded")
            },
        )
        .unwrap();
        assert_eq!(answer, "original intent recorded");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    }

    #[test]
    fn locked_recording_refuses_nonlocked_and_wrong_original_owner() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let before = fs::read(store.home.path.join("state.json")).unwrap();
        let called = std::cell::Cell::new(false);
        for state in [
            crate::types::WorktreeState::Creating,
            crate::types::WorktreeState::Active,
            crate::types::WorktreeState::Deleted,
        ] {
            let mut wrong = entry.clone();
            wrong.state = state;
            assert!(with_owned_locked_checked(
                &owner,
                &wrong,
                || Ok(()),
                |_| {
                    called.set(true);
                    Ok(())
                }
            )
            .is_err());
        }
        let mut wrong_owner = owner.clone();
        wrong_owner.base_commit = "b".repeat(40);
        assert!(with_owned_locked_checked(
            &wrong_owner,
            &entry,
            || Ok(()),
            |_| {
                called.set(true);
                Ok(())
            }
        )
        .is_err());
        assert!(!called.get());
        assert_eq!(
            fs::read(store.home.path.join("state.json")).unwrap(),
            before
        );
    }

    #[test]
    fn locked_recording_refuses_changed_full_entry_without_rewriting_it() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let mut expected = entry.clone();
        expected
            .extra
            .insert("future_entry".into(), serde_json::json!({"keep":8}));
        let before = fs::read(store.home.path.join("state.json")).unwrap();
        let called = std::cell::Cell::new(false);
        assert!(with_owned_locked_checked(
            &owner,
            &expected,
            || Ok(()),
            |_| {
                called.set(true);
                Ok(())
            }
        )
        .is_err());
        assert!(!called.get());
        assert_eq!(
            fs::read(store.home.path.join("state.json")).unwrap(),
            before
        );
    }

    #[test]
    fn locked_recording_rechecks_full_fingerprint_after_caller_validation() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let path = store.home.path.join("state.json");
        let calls = std::cell::Cell::new(0);
        let called = std::cell::Cell::new(false);
        let validate = || {
            calls.set(calls.get() + 1);
            let mut state: serde_json::Value =
                serde_json::from_slice(&fs::read(&path)?).map_err(|e| invalid(e.to_string()))?;
            // An external writer changes unrelated valid state on every slow
            // validation. The original entry itself still agrees throughout.
            state["external_generation"] = serde_json::json!(calls.get());
            fs::write(&path, serde_json::to_vec(&state).unwrap())?;
            Ok(())
        };
        assert!(with_owned_locked_checked(&owner, &entry, validate, |_| {
            called.set(true);
            Ok(())
        })
        .is_err());
        assert!(!called.get());
        let state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(state["external_generation"], calls.get());
        assert_eq!(
            state["active_worktrees"][&entry.branch],
            serde_json::to_value(&entry).unwrap()
        );
    }

    #[test]
    fn locked_recording_scoped_validator_refuses_changed_state_before_record_commit() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let path = store.home.path.join("state.json");
        let committed = std::cell::Cell::new(false);
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["external_writer"] = serde_json::json!("retain this replacement");
        let replacement = serde_json::to_vec(&state).unwrap();
        assert!(with_owned_locked_checked(
            &owner,
            &entry,
            || Ok(()),
            |pinned| {
                fs::write(&path, &replacement)?;
                pinned()?;
                committed.set(true);
                Ok(())
            }
        )
        .is_err());
        assert!(!committed.get());
        assert_eq!(fs::read(&path).unwrap(), replacement);
    }

    #[test]
    fn locked_recording_callback_failure_preserves_original_state() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let path = store.home.path.join("state.json");
        let before = fs::read(&path).unwrap();
        let result: Result<(), WorktreeError> = with_owned_locked_checked(
            &owner,
            &entry,
            || Ok(()),
            |pinned| {
                pinned()?;
                Err(invalid("Fixture durable recording refused"))
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn locked_recording_missing_or_replaced_state_home_is_never_initialized() {
        for replace in [false, true] {
            let (_tmp, owner, entry, store, _common) = locked_fixture();
            let retained = owner.intent.common.path.join("retained-original-state");
            fs::rename(&store.home.path, &retained).unwrap();
            if replace {
                fs::create_dir(&store.home.path).unwrap();
            }
            let called = std::cell::Cell::new(false);
            assert!(with_owned_locked_checked(
                &owner,
                &entry,
                || Ok(()),
                |_| {
                    called.set(true);
                    Ok(())
                }
            )
            .is_err());
            assert!(!called.get());
            assert!(retained.join("state.json").is_file());
            if replace {
                assert_eq!(fs::read_dir(&store.home.path).unwrap().count(), 0);
            } else {
                assert!(!store.home.path.exists());
            }
        }
    }

    #[test]
    fn locked_recording_missing_lock_file_is_never_created() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let state = store.home.path.join("state.json");
        let before = fs::read(&state).unwrap();
        let lock = store.home.path.join("state.lock");
        fs::remove_file(&lock).unwrap();
        let called = std::cell::Cell::new(false);
        assert!(with_owned_locked_checked(
            &owner,
            &entry,
            || Ok(()),
            |_| {
                called.set(true);
                Ok(())
            }
        )
        .is_err());
        assert!(!called.get());
        assert!(!lock.exists());
        assert_eq!(fs::read(state).unwrap(), before);
    }

    fn change_lock(path: &Path, retained: &Path, change: &str) {
        if change == "hardlink" {
            fs::hard_link(path, retained).unwrap();
        } else {
            fs::rename(path, retained).unwrap();
            match change {
                "replacement" => fs::write(path, b"retain replacement lock").unwrap(),
                "symlink" => std::os::unix::fs::symlink(retained, path).unwrap(),
                "missing" => {}
                _ => panic!("Unknown fixture change"),
            }
        }
    }

    #[test]
    fn locked_recording_final_validator_refuses_changed_held_lock() {
        for change in ["missing", "replacement", "symlink", "hardlink"] {
            let (_tmp, owner, entry, store, _common) = locked_fixture();
            let state = store.home.path.join("state.json");
            let before = fs::read(&state).unwrap();
            let inode = fs::metadata(&state).unwrap().ino();
            let lock = store.home.path.join("state.lock");
            let initial_payload = fs::read(&lock).unwrap();
            let retained = store.home.path.join("retained-lock");
            let changed = std::cell::Cell::new(false);
            let called = std::cell::Cell::new(false);
            let result = with_owned_locked_checked(
                &owner,
                &entry,
                || {
                    // Acquisition writes its payload after its own checks.
                    // Change the lock in the later final caller validator.
                    if !changed.get() && fs::read(&lock)? != initial_payload {
                        change_lock(&lock, &retained, change);
                        changed.set(true);
                    }
                    Ok(())
                },
                |_| {
                    called.set(true);
                    Ok(())
                },
            );
            assert!(changed.get(), "Final caller boundary was exercised");
            assert!(result.is_err(), "Changed lock must refuse: {change}");
            assert!(!called.get());
            assert_eq!(fs::read(&state).unwrap(), before);
            assert_eq!(fs::metadata(&state).unwrap().ino(), inode);
            if change == "replacement" {
                assert_eq!(fs::read(&lock).unwrap(), b"retain replacement lock");
            }
        }
    }

    #[test]
    fn locked_recording_scoped_validator_refuses_changed_held_lock() {
        for change in ["missing", "replacement", "symlink", "hardlink"] {
            let (_tmp, owner, entry, store, _common) = locked_fixture();
            let state = store.home.path.join("state.json");
            let before = fs::read(&state).unwrap();
            let lock = store.home.path.join("state.lock");
            let retained = store.home.path.join("retained-lock");
            let committed = std::cell::Cell::new(false);
            let result = with_owned_locked_checked(
                &owner,
                &entry,
                || Ok(()),
                |pinned| {
                    pinned()?;
                    change_lock(&lock, &retained, change);
                    pinned()?;
                    committed.set(true);
                    Ok(())
                },
            );
            assert!(result.is_err(), "Changed scoped lock must refuse: {change}");
            assert!(!committed.get());
            assert_eq!(fs::read(&state).unwrap(), before);
            if change == "replacement" {
                assert_eq!(fs::read(&lock).unwrap(), b"retain replacement lock");
            }
        }
    }

    #[test]
    fn locked_recording_postrecord_lock_change_keeps_original_intent() {
        let (_tmp, owner, entry, store, _common) = locked_fixture();
        let state = store.home.path.join("state.json");
        let before = fs::read(&state).unwrap();
        let lock = store.home.path.join("state.lock");
        let retained = store.home.path.join("retained-lock");
        let original_intent = owner.intent.data.path.join("fixture-original-intent");
        let result = with_owned_locked_checked(
            &owner,
            &entry,
            || Ok(()),
            |pinned| {
                pinned()?;
                fs::write(&original_intent, b"original recorded intent")?;
                change_lock(&lock, &retained, "replacement");
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read(original_intent).unwrap(),
            b"original recorded intent"
        );
        assert_eq!(fs::read(&state).unwrap(), before);
        assert_eq!(fs::read(&lock).unwrap(), b"retain replacement lock");
    }
}
fn name(value: &str) -> CString {
    CString::new(value).expect("fixed filename")
}

/// A historical directory identity. Capture is explicit, never adoption.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirectoryIdentity {
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}
impl DirectoryIdentity {
    pub fn capture(path: &Path) -> Result<Self, WorktreeError> {
        let file = open_directory(path)?;
        let meta = file.metadata()?;
        Ok(Self {
            path: path.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            extra: HashMap::new(),
        })
    }
    /// The directory at `path` is still this one: the same inode at the same
    /// path. The device number is kept as information only: macOS numbers a
    /// volume when it mounts it, so the same folder's number can change after a
    /// restart or an update (the volumes mounting in another order). A
    /// replacement at the path, a moved or restored folder, has another inode.
    pub fn validate(&self) -> Result<(), WorktreeError> {
        let current = Self::capture(&self.path)?;
        if !self.same_directory(&current) {
            return Err(invalid(
                "Owned directory identity changed; artifacts retained",
            ));
        }
        Ok(())
    }
    /// Whether `other` names the same directory: path and inode, whatever the
    /// volume's device number now.
    pub fn same_directory(&self, other: &Self) -> bool {
        self.path == other.path && self.inode == other.inode
    }
}

#[cfg(test)]
mod directory_identity_tests {
    use super::*;

    #[test]
    fn a_volume_renumbered_after_a_restart_keeps_the_identity_and_a_replacement_doesnt() {
        let temp = tempfile::tempdir().unwrap();
        // Restricted paths are opened without following links (`/var` is one).
        let root = temp.path().canonicalize().unwrap();
        let dir = root.join("repo");
        fs::create_dir(&dir).unwrap();
        let recorded = DirectoryIdentity::capture(&dir).unwrap();
        // The same folder after macOS numbered its volume differently.
        let mut renumbered = recorded.clone();
        renumbered.device = renumbered.device.wrapping_add(2);
        renumbered.validate().unwrap();
        // A folder replaced at the same path has another inode.
        fs::remove_dir(&dir).unwrap();
        let keep = root.join("keep");
        fs::create_dir(&keep).unwrap();
        fs::create_dir(&dir).unwrap();
        assert!(recorded.validate().is_err());
        assert!(renumbered.validate().is_err());
    }

    #[test]
    fn an_owner_intent_is_the_same_whatever_its_directories_device_numbers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dir = |name: &str| {
            let path = root.join(name);
            fs::create_dir_all(&path).unwrap();
            DirectoryIdentity::capture(&path).unwrap()
        };
        let intent = OwnerIntent {
            version: 1,
            session_id: uuid::Uuid::new_v4().to_string(),
            project_id: uuid::Uuid::new_v4().to_string(),
            data: dir("data"),
            root: dir("repo"),
            common: dir("repo/.git"),
            path: root.join("data/workspaces/x"),
            branch: "atlas/x".into(),
            extra: HashMap::new(),
        };
        let mut renumbered = intent.clone();
        for identity in [
            &mut renumbered.data,
            &mut renumbered.root,
            &mut renumbered.common,
        ] {
            identity.device = identity.device.wrapping_add(2);
        }
        assert!(intent.same_owner(&renumbered) && renumbered.same_owner(&intent));
        let mut other = renumbered.clone();
        other.root.inode += 1;
        assert!(!intent.same_owner(&other));
        let mut other = renumbered.clone();
        other.branch = "atlas/y".into();
        assert!(!intent.same_owner(&other));
    }
}

/// Shows that the aggregate disk limit was checked for one owned worktree
/// ([`Manager::check_owned_disk`](crate::Manager::check_owned_disk)). Only that makes one.
#[derive(Debug)]
pub struct DiskChecked {
    owner: OwnerIntent,
    /// The most the worktrees used then, and what was free.
    bytes: u64,
    available: Option<u64>,
}
impl DiskChecked {
    pub(crate) fn new(owner: &OwnerIntent, bytes: u64, available: Option<u64>) -> Self {
        Self {
            owner: owner.clone(),
            bytes,
            available,
        }
    }
    pub(crate) fn is_for(&self, owner: &OwnerIntent) -> bool {
        self.owner == *owner
    }
    /// Whether the worktrees are within the limit even if they took all the space that
    /// went since the check. False when that can't be told.
    pub(crate) fn still_within(
        &self,
        space: Option<&crate::util::FilesystemSpace>,
        percent: u8,
    ) -> bool {
        let (Some(space), Some(available)) = (space, self.available) else {
            return false;
        };
        let grown = available.saturating_sub(space.available);
        crate::guards::within_threshold(self.bytes.saturating_add(grown), space.total, percent)
    }
}

/// Frozen preparing intent. The private data directory is part of ownership.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OwnerIntent {
    pub version: u32,
    pub session_id: String,
    pub project_id: String,
    pub data: DirectoryIdentity,
    pub root: DirectoryIdentity,
    pub common: DirectoryIdentity,
    pub path: PathBuf,
    pub branch: String,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}
impl OwnerIntent {
    pub fn capture(
        session_id: &str,
        project_id: &str,
        data: &Path,
        root: &Path,
        common: &Path,
    ) -> Result<Self, WorktreeError> {
        let value = Self {
            version: 1,
            session_id: session_id.into(),
            project_id: project_id.into(),
            data: DirectoryIdentity::capture(data)?,
            root: DirectoryIdentity::capture(root)?,
            common: DirectoryIdentity::capture(common)?,
            path: data.join("workspaces").join(session_id),
            branch: format!("atlas/{session_id}"),
            extra: HashMap::new(),
        };
        value.validate()?;
        Ok(value)
    }
    /// Whether `other` is the same intent: every field equal, and its data,
    /// root and common directories the same directories (`same_directory`:
    /// path and inode), whatever their volume's device number now. A fresh
    /// capture and a stored intent agree after a restart renumbered the volume.
    pub fn same_owner(&self, other: &Self) -> bool {
        self.version == other.version
            && self.session_id == other.session_id
            && self.project_id == other.project_id
            && self.data.same_directory(&other.data)
            && self.root.same_directory(&other.root)
            && self.common.same_directory(&other.common)
            && self.path == other.path
            && self.branch == other.branch
            && self.extra == other.extra
    }
    pub fn validate(&self) -> Result<(), WorktreeError> {
        if self.version != 1
            || uuid::Uuid::parse_str(&self.session_id).is_err()
            || uuid::Uuid::parse_str(&self.project_id).is_err()
            || self.path != self.data.path.join("workspaces").join(&self.session_id)
            || self.branch != format!("atlas/{}", self.session_id)
        {
            return Err(invalid(
                "Invalid or unsupported owner intent; artifacts retained",
            ));
        }
        self.root.validate()?;
        self.common.validate()?;
        self.data.validate()?;
        open_directory(&self.data.path.join("workspaces"))?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OwnerRecord {
    #[serde(flatten)]
    pub intent: OwnerIntent,
    pub base_commit: String,
}
impl OwnerRecord {
    pub fn validate_metadata(&self) -> Result<(), WorktreeError> {
        // Stored records may refer to absent paths; reads never adopt or recreate them.
        if self.intent.version != 1
            || uuid::Uuid::parse_str(&self.intent.session_id).is_err()
            || uuid::Uuid::parse_str(&self.intent.project_id).is_err()
            || self.intent.path
                != self
                    .intent
                    .data
                    .path
                    .join("workspaces")
                    .join(&self.intent.session_id)
            || self.intent.branch != format!("atlas/{}", self.intent.session_id)
            || !valid_oid(&self.base_commit)
            || [&self.intent.root, &self.intent.common, &self.intent.data]
                .iter()
                .any(|dir| {
                    !dir.path.is_absolute()
                        || dir
                            .path
                            .components()
                            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
                })
        {
            return Err(invalid(
                "Invalid or unsupported stored ownership; artifacts retained",
            ));
        }
        Ok(())
    }
}
fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Walk every component with openat/O_NOFOLLOW; no symlink ancestor escapes.
fn open_directory(path: &Path) -> Result<File, WorktreeError> {
    if !path.is_absolute() {
        return Err(invalid("Restricted paths must be absolute"));
    }
    let fd = unsafe {
        libc::open(
            name("/").as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut directory = unsafe { File::from_raw_fd(fd) };
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                let part =
                    CString::new(part.as_bytes()).map_err(|_| invalid("Invalid path component"))?;
                let fd = unsafe {
                    libc::openat(
                        directory.as_raw_fd(),
                        part.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                directory = unsafe { File::from_raw_fd(fd) };
            }
            _ => return Err(invalid("Restricted paths contain noncanonical components")),
        }
    }
    Ok(directory)
}

/// Anchored bounded state I/O. Existing state is never replaced after a failed read.
pub(crate) struct Store {
    root: PathBuf,
    common: DirectoryIdentity,
    home: DirectoryIdentity,
    directory: File,
    owner: OwnerIntent,
}
impl Store {
    pub(crate) fn open(owner: &OwnerIntent) -> Result<Self, WorktreeError> {
        Self::open_inner(owner, true)
    }
    fn open_inner(owner: &OwnerIntent, create: bool) -> Result<Self, WorktreeError> {
        owner.validate()?;
        let common = &owner.common;
        common.validate()?;
        let parent = open_directory(&common.path)?;
        let home_path = common.path.join("atlas-iso");
        if create {
            let rc =
                unsafe { libc::mkdirat(parent.as_raw_fd(), name("atlas-iso").as_ptr(), 0o700) };
            if rc != 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(std::io::Error::last_os_error().into());
            }
            if rc == 0 {
                parent.sync_all()?;
            }
        }
        common.validate()?;
        let directory = open_directory(&home_path)?;
        let home = DirectoryIdentity::capture(&home_path)?;
        let value = Self {
            root: owner.root.path.clone(),
            common: common.clone(),
            home,
            directory,
            owner: owner.clone(),
        };
        value.validate()?;
        Ok(value)
    }
    fn validate(&self) -> Result<(), WorktreeError> {
        self.owner.validate()?;
        self.common.validate()?;
        self.home.validate()?;
        let meta = self.directory.metadata()?;
        if meta.dev() != self.home.device || meta.ino() != self.home.inode {
            return Err(invalid("ISO state directory identity changed"));
        }
        Ok(())
    }
    pub(crate) fn read(&self) -> Result<StateV2, WorktreeError> {
        self.validate()?;
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name("state.json").as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return if error.kind() == std::io::ErrorKind::NotFound {
                Ok(StateV2::new_empty(crate::state::compute_repo_id(
                    &self.root,
                )))
            } else {
                Err(error.into())
            };
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > STATE_LIMIT as u64 {
            return Err(invalid(
                "ISO metadata must be a bounded regular singly-linked file; retained",
            ));
        }
        let mut bytes = Vec::new();
        file.take((STATE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > STATE_LIMIT {
            return Err(invalid("ISO metadata exceeds restricted limit; retained"));
        }
        let raw: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| invalid(format!("Invalid ISO state; retained: {e}")))?;
        let object = raw.as_object().ok_or_else(|| {
            invalid("ISO state must be an object with an explicit supported version; retained")
        })?;
        let version = match (object.get("schema_version"), object.get("version")) {
            (Some(v), None) | (None, Some(v)) => v.as_u64(),
            (Some(a), Some(b)) if a == b => a.as_u64(),
            _ => None,
        }
        .filter(|v| matches!(v, 1 | 2))
        .ok_or_else(|| {
            invalid("ISO state requires an explicit supported integer version; retained")
        })?;
        if (version == 1 && !raw["worktrees"].is_object())
            || (version == 2 && !raw["active_worktrees"].is_object())
        {
            return Err(invalid(
                "ISO state requires its versioned worktree map; retained",
            ));
        }
        // General enum decoding degrades unknown states to Broken. Restricted writers
        // must preserve those original bytes instead of rewriting future semantics.
        for bucket in ["active_worktrees", "worktrees"] {
            if let Some(entries) = raw[bucket].as_object() {
                for value in entries.values() {
                    if !matches!(
                        value["state"].as_str(),
                        Some(
                            "Pending"
                                | "Creating"
                                | "Active"
                                | "Merging"
                                | "Deleting"
                                | "Deleted"
                                | "Orphaned"
                                | "Broken"
                                | "Locked"
                        )
                    ) {
                        return Err(invalid("Unknown ISO lifecycle state; retained"));
                    }
                }
            }
        }
        let legacy_extra = if version == 1 {
            raw.as_object()
                .map(|o| {
                    o.iter()
                        .filter(|(k, _)| {
                            !matches!(
                                k.as_str(),
                                "version" | "schema_version" | "repo_id" | "worktrees"
                            )
                        })
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<HashMap<_, _>>()
                })
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        let mut state = crate::state::migrate(raw)?;
        state.extra.extend(legacy_extra);
        for (key, entry) in &state.active_worktrees {
            if key != &entry.branch
                || !Path::new(&entry.path).is_absolute()
                || !valid_oid(&entry.base_commit)
                || uuid::Uuid::parse_str(&entry.session_uuid).is_err()
            {
                return Err(invalid("Contradictory ISO worktree metadata; retained"));
            }
            if let Some(raw) = entry.extra.get(OWNER_KEY) {
                let owner: OwnerRecord = serde_json::from_value(raw.clone())
                    .map_err(|e| invalid(format!("Invalid owner record: {e}")))?;
                owner.validate_metadata()?;
                if owner.intent.path != Path::new(&entry.path)
                    || owner.intent.branch != entry.branch
                    || owner.base_commit != entry.base_commit
                {
                    return Err(invalid("Owner record contradicts ISO metadata; retained"));
                }
            }
        }
        self.validate()?;
        Ok(state)
    }
    pub(crate) fn update(
        &self,
        update: impl FnOnce(&mut StateV2) -> Result<(), WorktreeError>,
    ) -> Result<StateV2, WorktreeError> {
        self.update_checked(update, || Ok(()))
    }
    fn update_checked(
        &self,
        update: impl FnOnce(&mut StateV2) -> Result<(), WorktreeError>,
        validate: impl Fn() -> Result<(), WorktreeError>,
    ) -> Result<StateV2, WorktreeError> {
        let _lock = crate::lock::StateLock::acquire_existing_checked(
            &self.home.path.join("state.lock"),
            5000,
            || {
                self.validate()?;
                validate()
            },
        )?;
        let before = self.fingerprint()?;
        let mut state = self.read()?;
        update(&mut state)?;
        self.validate()?;
        validate()?;
        // Refuse a legacy temp symlink/file rather than touching or hiding it.
        let legacy = self.home.path.join("state.json.tmp");
        match fs::symlink_metadata(&legacy) {
            Ok(_) => {
                return Err(invalid(
                    "Existing ISO temporary state requires inspection; retained",
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        state.last_modified = crate::timestamp::now();
        let bytes = serde_json::to_vec_pretty(&state).map_err(|e| invalid(e.to_string()))?;
        if bytes.len() > STATE_LIMIT {
            return Err(invalid("Updated ISO state exceeds restricted limit"));
        }
        let tmp = name(&format!(".state-{}.tmp", uuid::Uuid::new_v4()));
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let result: Result<(), WorktreeError> = (|| {
            let mut file = unsafe { File::from_raw_fd(fd) };
            file.write_all(&bytes)?;
            file.sync_all()?;
            self.validate()?;
            // Re-read before rename: reject replaced symlinks, corrupt or future state.
            self.read()?;
            if self.fingerprint()? != before {
                return Err(invalid(
                    "ISO state changed during transaction; replacement retained",
                ));
            }
            validate()?;
            if unsafe {
                libc::renameat(
                    self.directory.as_raw_fd(),
                    tmp.as_ptr(),
                    self.directory.as_raw_fd(),
                    name("state.json").as_ptr(),
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            self.directory.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            unsafe {
                libc::unlinkat(self.directory.as_raw_fd(), tmp.as_ptr(), 0);
            }
        }
        result?;
        Ok(state)
    }
    fn fingerprint(&self) -> Result<Option<(u64, u64, Vec<u8>)>, WorktreeError> {
        use sha2::{Digest, Sha256};
        self.validate()?;
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name("state.json").as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return if e.kind() == std::io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e.into())
            };
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > STATE_LIMIT as u64 {
            return Err(invalid("Invalid ISO state file; retained"));
        }
        let mut bytes = Vec::new();
        file.take((STATE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > STATE_LIMIT {
            return Err(invalid("Oversized ISO state; retained"));
        }
        Ok(Some((
            meta.dev(),
            meta.ino(),
            Sha256::digest(bytes).to_vec(),
        )))
    }
}

/// Validate the worker's exact retained result before launching any executable.
/// Missing metadata is unavailable, never initialized or adopted by this read.
pub fn created_owner(intent: &OwnerIntent) -> Result<OwnerRecord, WorktreeError> {
    let store = Store::open_inner(intent, false)?;
    let state = store.read()?;
    let entry = state
        .active_worktrees
        .get(&intent.branch)
        .ok_or_else(|| invalid("Owner metadata is missing; workspace retained"))?;
    let record: OwnerRecord = serde_json::from_value(
        entry
            .extra
            .get(OWNER_KEY)
            .ok_or_else(|| invalid("Owner metadata is missing; workspace retained"))?
            .clone(),
    )
    .map_err(|e| invalid(e.to_string()))?;
    if !record.intent.same_owner(intent)
        || entry.state != crate::types::WorktreeState::Locked
        || entry.path != intent.path.to_string_lossy()
        || entry.base_commit != record.base_commit
    {
        return Err(invalid(
            "Owner record does not match the frozen locked workspace; retained",
        ));
    }
    record.validate_metadata()?;
    Ok(record)
}

/// Read-only restricted inspection. No mkdir, lock write, sweep or migration write.
pub fn retained_entry(
    intent: &OwnerIntent,
) -> Result<Option<crate::state::ActiveWorktreeEntry>, WorktreeError> {
    intent.validate()?;
    match fs::symlink_metadata(intent.common.path.join("atlas-iso")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let store = Store::open_inner(intent, false)?;
    let state = store.read()?;
    Ok(state.active_worktrees.get(&intent.branch).cloned())
}

/// Change only an exactly matched, already-owned Creating entry to Locked.
/// Caller holds the common operation lock and a durable owner intent/proof.
/// This never adopts an owner, initializes a home, sweeps, unlocks or removes.
pub fn retain_materialized(
    owner: &OwnerRecord,
    expected: &crate::state::ActiveWorktreeEntry,
    validate: impl Fn() -> Result<(), WorktreeError>,
) -> Result<(), WorktreeError> {
    owner.validate_metadata()?;
    owner.intent.validate()?;
    if expected.state != crate::types::WorktreeState::Creating
        || expected.path != owner.intent.path.to_string_lossy()
        || expected.branch != owner.intent.branch
        || expected.base_commit != owner.base_commit
        || expected.extra.get(OWNER_KEY)
            != Some(&serde_json::to_value(owner).map_err(|e| invalid(e.to_string()))?)
    {
        return Err(invalid("Exact owned Creating intent required; retained"));
    }
    let store = Store::open_inner(&owner.intent, false)?;
    store.update_checked(
        |state| {
            let entry = state
                .active_worktrees
                .get_mut(&owner.intent.branch)
                .ok_or_else(|| invalid("Retained creation entry disappeared"))?;
            if serde_json::to_value(&*entry).map_err(|e| invalid(e.to_string()))?
                != serde_json::to_value(expected).map_err(|e| invalid(e.to_string()))?
            {
                return Err(invalid("Retained creation evidence changed; preserved"));
            }
            entry.state = crate::types::WorktreeState::Locked;
            Ok(())
        },
        validate,
    )?;
    Ok(())
}

/// Run a caller's diagnostic recording callback under the existing ISO lock.
/// Caller holds the common operation lock. ISO entry/lifecycle/files are never
/// rewritten, initialized or swept. This does not grant worktree ownership.
pub fn with_owned_creating_checked<T>(
    owner: &OwnerRecord,
    expected: &crate::state::ActiveWorktreeEntry,
    validate: impl Fn() -> Result<(), WorktreeError>,
    record: impl FnOnce() -> Result<T, WorktreeError>,
) -> Result<T, WorktreeError> {
    owner.validate_metadata()?;
    owner.intent.validate()?;
    if expected.state != crate::types::WorktreeState::Creating
        || expected.path != owner.intent.path.to_string_lossy()
        || expected.branch != owner.intent.branch
        || expected.base_commit != owner.base_commit
        || expected.extra.get(OWNER_KEY)
            != Some(&serde_json::to_value(owner).map_err(|e| invalid(e.to_string()))?)
    {
        return Err(invalid("Exact owned Creating intent required; retained"));
    }
    let store = Store::open_inner(&owner.intent, false)?;
    let _lock = crate::lock::StateLock::acquire_existing_checked(
        &store.home.path.join("state.lock"),
        5000,
        || {
            store.validate()?;
            validate()
        },
    )?;
    let before = store.fingerprint()?;
    let state = store.read()?;
    let observed = state.active_worktrees.get(&owner.intent.branch);
    if observed
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| invalid(e.to_string()))?
        != Some(serde_json::to_value(expected).map_err(|e| invalid(e.to_string()))?)
    {
        return Err(invalid("Retained creation evidence changed; preserved"));
    }
    validate()?;
    store.validate()?;
    store.read()?;
    if store.fingerprint()? != before {
        return Err(invalid(
            "ISO state changed before diagnostic recording; retained",
        ));
    }
    validate()?;
    record()
}

/// Record an original intent under an existing, exactly owned Locked entry.
/// Caller holds the common operation lock. This never rewrites ISO state,
/// initializes a home, unlocks or removes anything. The callback may record an
/// original intent only; neither its result nor the scoped validator grants
/// deletion authority. A later SQL recorder must call the scoped validator
/// after its own checks immediately before committing its transaction.
///
/// If the callback already committed before a later validation fails, its
/// original intent remains unresolved; this function cannot roll it back.
pub fn with_owned_locked_checked<T>(
    owner: &OwnerRecord,
    expected: &crate::state::ActiveWorktreeEntry,
    validate: impl Fn() -> Result<(), WorktreeError>,
    record: impl FnOnce(&dyn Fn() -> Result<(), WorktreeError>) -> Result<T, WorktreeError>,
) -> Result<T, WorktreeError> {
    with_exact_locked_checked(owner, expected, validate, record)
}

/// Dedicated file-cleanup scope. Caller holds the common operation lock and
/// owns explicit confirmation, original stopped-session/journal/content proof.
/// Only validated original workspace file entries may be removed; this scope
/// preserves ISO state, owner, Git registration/lock and branch metadata exactly.
/// It does not unlock, prune, sweep, initialize state or authorize restart retry.
/// The original workspace may become absent; scoped validation still requires
/// unchanged source/data/home/state/lock/entry evidence throughout the callback.
pub fn with_owned_locked_files_checked<T>(
    owner: &OwnerRecord,
    expected: &crate::state::ActiveWorktreeEntry,
    validate: impl Fn() -> Result<(), WorktreeError>,
    remove_files: impl FnOnce(&dyn Fn() -> Result<(), WorktreeError>) -> Result<T, WorktreeError>,
) -> Result<T, WorktreeError> {
    with_exact_locked_checked(owner, expected, validate, remove_files)
}

fn with_exact_locked_checked<T>(
    owner: &OwnerRecord,
    expected: &crate::state::ActiveWorktreeEntry,
    validate: impl Fn() -> Result<(), WorktreeError>,
    record: impl FnOnce(&dyn Fn() -> Result<(), WorktreeError>) -> Result<T, WorktreeError>,
) -> Result<T, WorktreeError> {
    owner.validate_metadata()?;
    owner.intent.validate()?;
    if expected.state != crate::types::WorktreeState::Locked
        || expected.path != owner.intent.path.to_string_lossy()
        || expected.branch != owner.intent.branch
        || expected.base_commit != owner.base_commit
        || expected.extra.get(OWNER_KEY)
            != Some(&serde_json::to_value(owner).map_err(|e| invalid(e.to_string()))?)
    {
        return Err(invalid("Exact owned Locked entry required; retained"));
    }
    let store = Store::open_inner(&owner.intent, false)?;
    let before = store.fingerprint()?;
    let expected_value = serde_json::to_value(expected).map_err(|e| invalid(e.to_string()))?;
    let pinned = || -> Result<(), WorktreeError> {
        owner.intent.validate()?;
        store.validate()?;
        let state = store.read()?;
        let observed = state
            .active_worktrees
            .get(&owner.intent.branch)
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| invalid(e.to_string()))?;
        if observed.as_ref() != Some(&expected_value) || store.fingerprint()? != before {
            return Err(invalid("Original Locked state changed; intent retained"));
        }
        owner.intent.validate()?;
        store.validate()
    };
    pinned()?;
    let lock = crate::lock::StateLock::acquire_present_checked(
        &store.home.path.join("state.lock"),
        5000,
        || {
            validate()?;
            pinned()
        },
    )?;
    let locked_pinned = || -> Result<(), WorktreeError> {
        pinned()?;
        lock.validate_held()?;
        owner.intent.validate()?;
        store.validate()
    };
    // No potentially slow caller/Git/SQL validator may follow this last exact
    // filesystem/state proof before entering the recording callback.
    validate()?;
    locked_pinned()?;
    let result = record(&locked_pinned)?;
    locked_pinned()?;
    Ok(result)
}

/// After a confirmed cleanup removed an owned workspace's files: drop its exact
/// Locked entry. Caller holds the common operation lock and a durable journal.
/// Returns false when the entry (or the whole state home) is already gone, so
/// an interrupted forget can be explicitly repeated. A changed entry, owner or
/// state is refused and retained; no other entry is touched.
pub fn forget_cleaned(
    owner: &OwnerRecord,
    expected: &crate::state::ActiveWorktreeEntry,
    validate: impl Fn() -> Result<(), WorktreeError>,
) -> Result<bool, WorktreeError> {
    owner.validate_metadata()?;
    owner.intent.validate()?;
    if expected.state != crate::types::WorktreeState::Locked
        || expected.path != owner.intent.path.to_string_lossy()
        || expected.branch != owner.intent.branch
        || expected.base_commit != owner.base_commit
        || expected.extra.get(OWNER_KEY)
            != Some(&serde_json::to_value(owner).map_err(|e| invalid(e.to_string()))?)
    {
        return Err(invalid("Exact owned Locked entry required; retained"));
    }
    match fs::symlink_metadata(owner.intent.common.path.join("atlas-iso")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let store = Store::open_inner(&owner.intent, false)?;
    if !store
        .read()?
        .active_worktrees
        .contains_key(&owner.intent.branch)
    {
        return Ok(false);
    }
    let expected_value = serde_json::to_value(expected).map_err(|e| invalid(e.to_string()))?;
    store.update_checked(
        |state| {
            let entry = state
                .active_worktrees
                .get(&owner.intent.branch)
                .ok_or_else(|| invalid("Cleaned entry disappeared during forget; retained"))?;
            if serde_json::to_value(entry).map_err(|e| invalid(e.to_string()))? != expected_value {
                return Err(invalid("Cleaned entry changed; retained"));
            }
            state.active_worktrees.remove(&owner.intent.branch);
            Ok(())
        },
        validate,
    )?;
    Ok(true)
}

/// After the owner discarded a workspace, or found that its folder is gone:
/// drop the entry this intent owns, whatever its lifecycle state (Locked,
/// or Creating after an interrupted creation). Caller holds the common
/// operation lock. Nothing is forgotten while anything exists at the
/// workspace's path. Returns false when the entry (or the whole state home)
/// is already gone, so an interrupted forget can be repeated. An entry of
/// another owner, path or branch is refused and retained; no other entry is
/// touched.
pub fn forget_owned(
    intent: &OwnerIntent,
    validate: impl Fn() -> Result<(), WorktreeError>,
) -> Result<bool, WorktreeError> {
    intent.validate()?;
    let absent = || match fs::symlink_metadata(&intent.path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(WorktreeError::from(error)),
        Ok(_) => Err(invalid("The workspace folder exists; entry retained")),
    };
    absent()?;
    match fs::symlink_metadata(intent.common.path.join("atlas-iso")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let store = Store::open_inner(intent, false)?;
    if !store.read()?.active_worktrees.contains_key(&intent.branch) {
        return Ok(false);
    }
    store.update_checked(
        |state| {
            let entry = state
                .active_worktrees
                .get(&intent.branch)
                .ok_or_else(|| invalid("Owned entry disappeared during forget; retained"))?;
            let record: OwnerRecord = serde_json::from_value(
                entry
                    .extra
                    .get(OWNER_KEY)
                    .ok_or_else(|| invalid("Entry has no owner; retained"))?
                    .clone(),
            )
            .map_err(|e| invalid(e.to_string()))?;
            // The stored intent may carry fields of its creation; the rest
            // must be this owner's.
            let mut comparable = intent.clone();
            comparable.extra = record.intent.extra.clone();
            if !record.intent.same_owner(&comparable)
                || entry.path != intent.path.to_string_lossy()
                || entry.branch != intent.branch
            {
                return Err(invalid("Entry belongs to another owner; retained"));
            }
            state.active_worktrees.remove(&intent.branch);
            Ok(())
        },
        || {
            absent()?;
            validate()
        },
    )?;
    Ok(true)
}

/// When no owned worktree is registered in a repository any more,
/// remove its `atlas-iso` state folder. Caller holds the repository's
/// common operation lock and validates it in `validate`. The folder goes only
/// if its state lists no active or stale worktree and no port lease, and it
/// holds nothing but `state.json` and `state.lock`; otherwise it is kept and
/// false is returned. Unreadable or future state is kept.
pub fn remove_empty_home(
    common: &DirectoryIdentity,
    validate: impl Fn() -> Result<(), WorktreeError>,
) -> Result<bool, WorktreeError> {
    common.validate()?;
    let parent = open_directory(&common.path)?;
    let home_path = common.path.join("atlas-iso");
    match fs::symlink_metadata(&home_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_dir() => return Ok(false),
        Ok(_) => {}
    }
    let home = DirectoryIdentity::capture(&home_path)?;
    let directory = open_directory(&home_path)?;
    let lock = crate::lock::StateLock::acquire_present_checked(
        &home_path.join("state.lock"),
        2000,
        || {
            validate()?;
            home.validate()
        },
    )?;
    let names = || -> Result<Vec<String>, WorktreeError> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&home_path)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
            if names.len() > 8 {
                break;
            }
        }
        names.sort();
        Ok(names)
    };
    if names()? != ["state.json", "state.lock"] {
        return Ok(false);
    }
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name("state.json").as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > STATE_LIMIT as u64 {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    file.take((STATE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    let Ok(state) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(false);
    };
    let empty = |key: &str| match state.get(key) {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Object(map)) => map.is_empty(),
        Some(serde_json::Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    };
    let version = state
        .get("schema_version")
        .or_else(|| state.get("version"))
        .and_then(serde_json::Value::as_u64);
    if !matches!(version, Some(1 | 2))
        || !empty("active_worktrees")
        || !empty("worktrees")
        || !empty("stale_worktrees")
        || !empty("port_leases")
    {
        return Ok(false);
    }
    validate()?;
    lock.validate_held()?;
    home.validate()?;
    if names()? != ["state.json", "state.lock"] {
        return Ok(false);
    }
    for leaf in ["state.json", "state.lock"] {
        if unsafe { libc::unlinkat(directory.as_raw_fd(), name(leaf).as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    drop(lock);
    if unsafe {
        libc::unlinkat(
            parent.as_raw_fd(),
            name("atlas-iso").as_ptr(),
            libc::AT_REMOVEDIR,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    parent.sync_all()?;
    Ok(true)
}

/// Explicit legacy adoption only: add the absent owner to an exactly matched
/// retained Locked entry. Caller holds the common lock and durable frozen
/// adoption intent/proof. Never replace an owner or change lifecycle/baseline.
pub fn adopt_legacy_owner(
    owner: &OwnerRecord,
    expected: &crate::state::ActiveWorktreeEntry,
    validate: impl Fn() -> Result<(), WorktreeError>,
) -> Result<(), WorktreeError> {
    owner.validate_metadata()?;
    owner.intent.validate()?;
    if expected.state != crate::types::WorktreeState::Locked
        || expected.path != owner.intent.path.to_string_lossy()
        || expected.branch != owner.intent.branch
        || expected.base_commit != owner.base_commit
        || expected.extra.contains_key(OWNER_KEY)
    {
        return Err(invalid(
            "Exact ownerless Locked legacy entry required; retained",
        ));
    }
    let store = Store::open_inner(&owner.intent, false)?;
    store.update_checked(
        |state| {
            let entry = state
                .active_worktrees
                .get_mut(&owner.intent.branch)
                .ok_or_else(|| invalid("Legacy adoption entry disappeared; retained"))?;
            if serde_json::to_value(&*entry).map_err(|e| invalid(e.to_string()))?
                != serde_json::to_value(expected).map_err(|e| invalid(e.to_string()))?
            {
                return Err(invalid("Legacy adoption evidence changed; retained"));
            }
            entry.extra.insert(
                OWNER_KEY.into(),
                serde_json::to_value(owner).map_err(|e| invalid(e.to_string()))?,
            );
            Ok(())
        },
        validate,
    )?;
    Ok(())
}
