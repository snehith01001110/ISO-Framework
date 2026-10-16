//! Setup values belong to a single call, even across independent Managers.
#![cfg(unix)]
mod common;

use iso_code::{
    AttachOptions, Config, CreateOptions, EcosystemAdapter, Manager, ReflinkMode, SetupContext,
    SetupEnvironment, ShellCommandAdapter, WorktreeError,
};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
    sync::{mpsc, Mutex},
    time::Duration,
};

const KEYS: [&str; 11] = [
    "ISO_CODE_PATH",
    "ISO_CODE_BRANCH",
    "ISO_CODE_REPO",
    "ISO_CODE_NAME",
    "ISO_CODE_PORT",
    "ISO_CODE_UUID",
    "CCMANAGER_WORKTREE_PATH",
    "CCMANAGER_BRANCH_NAME",
    "CCMANAGER_GIT_ROOT",
    "WM_WORKTREE_PATH",
    "WM_PROJECT_ROOT",
];
fn parent_environment() -> Vec<Option<OsString>> {
    KEYS.iter().map(std::env::var_os).collect()
}
fn parse_environment(bytes: &[u8]) -> HashMap<String, String> {
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.into(), value.into()))
        .collect()
}
fn assert_pairs(environment: &SetupEnvironment, actual: &HashMap<String, String>) {
    for (key, value) in environment.as_pairs() {
        assert_eq!(
            actual.get(key).map(String::as_str),
            Some(value),
            "wrong child value for {key}"
        );
    }
}

struct OverlappingAdapter {
    entered: mpsc::Sender<(PathBuf, SetupEnvironment, ReflinkMode)>,
    release: Mutex<mpsc::Receiver<()>>,
    shell: ShellCommandAdapter,
    fail: bool,
}
impl EcosystemAdapter for OverlappingAdapter {
    fn name(&self) -> &str {
        "overlapping-environment-probe"
    }
    fn detect(&self, _: &Path) -> bool {
        true
    }
    fn setup(
        &self,
        path: &Path,
        source: &Path,
        context: &SetupContext,
    ) -> Result<(), WorktreeError> {
        let environment = context
            .environment
            .as_ref()
            .expect("Manager must supply its own environment");
        self.entered
            .send((
                path.to_path_buf(),
                environment.clone(),
                context.reflink_mode,
            ))
            .unwrap();
        // Both Managers remain inside setup until the parent observes both contexts.
        self.release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        let child = Command::new("/usr/bin/env")
            .current_dir(path)
            .envs(environment.as_pairs())
            .output()
            .unwrap();
        assert!(child.status.success());
        assert_pairs(environment, &parse_environment(&child.stdout));
        self.shell.setup(path, source, context)?;
        assert_pairs(
            environment,
            &parse_environment(&std::fs::read(path.join(".setup-env")).unwrap()),
        );
        // Teardown replays the same snapshot, independent of process globals.
        self.shell.teardown(path)?;
        assert_pairs(
            environment,
            &parse_environment(&std::fs::read(path.join(".teardown-env")).unwrap()),
        );
        if self.fail {
            Err(WorktreeError::StateCorrupted {
                reason: "intentional setup failure".into(),
            })
        } else {
            Ok(())
        }
    }
    fn teardown(&self, _: &Path) -> Result<(), WorktreeError> {
        Ok(())
    }
}

fn overlapping_setups(attach: bool, fail: bool) {
    let before = parent_environment();
    let repositories = [common::create_test_repo(), common::create_test_repo()];
    let (entered_tx, entered_rx) = mpsc::channel();
    let mut releases = Vec::new();
    let mut workers = Vec::new();
    let mut expected = Vec::new();
    for (index, repository) in repositories.iter().enumerate() {
        let root = dunce::canonicalize(repository.path()).unwrap();
        let path = root.join(format!("workspace-{index}"));
        let branch = format!("branch-{index}");
        if attach {
            common::run_git(
                &root,
                &["worktree", "add", "-b", &branch, path.to_str().unwrap()],
            );
        }
        let mut config = Config::default();
        config.creator_name = format!("creator-{index}");
        config.home_override = Some(root.join("private-iso"));
        let (release_tx, release_rx) = mpsc::channel();
        releases.push(release_tx);
        let adapter = OverlappingAdapter {
            entered: entered_tx.clone(),
            release: Mutex::new(release_rx),
            fail,
            shell: ShellCommandAdapter::new()
                .with_post_create("env > .setup-env")
                .with_pre_delete("env > .teardown-env"),
        };
        let manager = Manager::with_adapter(&root, config, Some(Box::new(adapter))).unwrap();
        expected.push((root, path.clone(), branch.clone()));
        workers.push(std::thread::spawn(move || {
            if attach {
                let mut options = AttachOptions::default();
                options.setup = true;
                options.allocate_port = true;
                manager.attach(&path, options)
            } else {
                let mut options = CreateOptions::default();
                options.setup = true;
                options.allocate_port = true;
                options.reflink_mode = ReflinkMode::Disabled;
                manager
                    .create(&branch, &path, options)
                    .map(|(handle, _)| handle)
            }
        }));
    }
    drop(entered_tx);
    let observed: Vec<_> = (0..2)
        .map(|_| entered_rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .collect();
    assert_eq!(
        parent_environment(),
        before,
        "overlapping setup changed the parent environment"
    );
    assert_ne!(observed[0].1.uuid, observed[1].1.uuid);
    for (path, environment, mode) in &observed {
        let (root, expected_path, branch) = expected.iter().find(|(_, p, _)| p == path).unwrap();
        let index = expected.iter().position(|(_, p, _)| p == path).unwrap();
        assert_eq!(Path::new(&environment.path), expected_path);
        assert_eq!(Path::new(&environment.repo), root);
        assert_eq!(&environment.branch, branch);
        assert_eq!(environment.name, format!("creator-{index}"));
        // Existing attach recovers a stale lease, but does not allocate a new
        // lease for an unmanaged Git worktree. Preserve that behavior.
        if attach {
            assert!(environment.port.is_empty());
        } else {
            assert!(!environment.port.is_empty());
        }
        uuid::Uuid::parse_str(&environment.uuid).unwrap();
        assert_eq!(
            *mode,
            if attach {
                ReflinkMode::default()
            } else {
                ReflinkMode::Disabled
            }
        );
    }
    for release in releases {
        release.send(()).unwrap();
    }
    for (index, worker) in workers.into_iter().enumerate() {
        let result = worker.join().unwrap();
        if fail && !attach {
            assert!(matches!(
                result,
                Err(WorktreeError::AdapterSetupFailed { .. })
            ));
            assert!(
                !expected[index].1.exists(),
                "failed create must retain existing rollback behavior"
            );
        } else {
            let handle = result.unwrap();
            let (_, environment, _) = observed
                .iter()
                .find(|(path, _, _)| path == &handle.path)
                .unwrap();
            assert_eq!(handle.session_uuid, environment.uuid);
            assert_eq!(
                handle.port.map(|port| port.to_string()).unwrap_or_default(),
                environment.port
            );
            assert_eq!(handle.setup_complete, !fail);
            assert!(
                handle.path.exists(),
                "attach failure must retain the worktree"
            );
        }
        assert_eq!(
            parent_environment(),
            before,
            "setup completion changed the parent environment"
        );
    }
}

#[test]
fn concurrent_create_contexts_and_children_are_isolated() {
    overlapping_setups(false, false);
}
#[test]
fn concurrent_attach_contexts_and_children_are_isolated() {
    overlapping_setups(true, false);
}
#[test]
fn concurrent_create_failure_preserves_environment_and_rollback() {
    overlapping_setups(false, true);
}
#[test]
fn concurrent_attach_failure_preserves_environment_and_worktrees() {
    overlapping_setups(true, true);
}

#[test]
fn inherited_sentinel_worker() {
    if std::env::var_os("ATLAS_ISO_ENV_SENTINEL_WORKER").is_none() {
        return;
    }
    for key in KEYS {
        assert_eq!(
            std::env::var(key).unwrap(),
            format!("parent-sentinel-{key}")
        );
    }
    for attach in [false, true] {
        for fail in [false, true] {
            overlapping_setups(attach, fail);
        }
    }
}
#[test]
fn sentinel_values_survive_overlapping_success_and_failure() {
    // Set only a disposable child's environment, never this test process's globals.
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "inherited_sentinel_worker", "--nocapture"])
        .env("ATLAS_ISO_ENV_SENTINEL_WORKER", "1")
        .envs(KEYS.map(|key| (key, format!("parent-sentinel-{key}"))))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "sentinel child failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
