//! Regression usable unchanged on the pre-fix API: overlapping setup must not
//! write process-wide variables, even temporarily while callbacks are blocked.
mod common;
use iso_code::{Config, CreateOptions, EcosystemAdapter, Manager, SetupContext, WorktreeError};
use std::{
    path::Path,
    sync::{mpsc, Mutex},
    time::Duration,
};

struct PausedSetup {
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}
impl EcosystemAdapter for PausedSetup {
    fn name(&self) -> &str {
        "paused-setup"
    }
    fn detect(&self, _: &Path) -> bool {
        true
    }
    fn setup(&self, _: &Path, _: &Path, _: &SetupContext) -> Result<(), WorktreeError> {
        self.entered.send(()).unwrap();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        Ok(())
    }
    fn teardown(&self, _: &Path) -> Result<(), WorktreeError> {
        Ok(())
    }
}
#[test]
fn overlapping_setup_never_changes_process_environment() {
    let keys = [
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
    let snapshot = || keys.map(std::env::var_os);
    let before = snapshot();
    let repos = [common::create_test_repo(), common::create_test_repo()];
    let (entered_tx, entered_rx) = mpsc::channel();
    let mut releases = Vec::new();
    let mut workers = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        let (release_tx, release_rx) = mpsc::channel();
        releases.push(release_tx);
        let adapter = PausedSetup {
            entered: entered_tx.clone(),
            release: Mutex::new(release_rx),
        };
        let manager =
            Manager::with_adapter(repo.path(), Config::default(), Some(Box::new(adapter))).unwrap();
        let path = repo.path().join(format!("workspace-{index}"));
        workers.push(std::thread::spawn(move || {
            let mut options = CreateOptions::default();
            options.setup = true;
            manager
                .create(format!("branch-{index}"), path, options)
                .unwrap();
        }));
    }
    drop(entered_tx);
    for _ in 0..2 {
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    let during = snapshot();
    // Release and join our workers before reporting failure; retain no blocked callbacks.
    for release in releases {
        release.send(()).unwrap();
    }
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(
        during, before,
        "setup temporarily changed process-wide variables"
    );
    assert_eq!(
        snapshot(),
        before,
        "setup completion changed process-wide variables"
    );
}
