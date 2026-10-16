//! Ecosystem adapter trait and per-call setup environment.
//!
//! An [`EcosystemAdapter`] bootstraps language- or framework-specific state
//! inside a new worktree (e.g. `npm install`, copying `.env`, creating a
//! `uv` venv) and tears that state down when the worktree is deleted.
//!
//! The core library supplies owned [`SetupEnvironment`] values in
//! [`SetupContext`]. Adapters read the context or explicitly forward its pairs
//! through [`std::process::Command::envs`]. Setup never changes process globals.
//!
//! PRD reference: Section 6 (EcosystemAdapter Trait). The trait signature is
//! authoritative — do not add or rename methods in place; new capabilities
//! get new methods with sensible defaults.

use std::path::Path;

use crate::error::WorktreeError;
use crate::types::ReflinkMode;

/// Trait for language/framework-specific setup in new worktrees.
///
/// ## Per-call environment supplied to `setup()`
///
/// The core library supplies 11 environment values for every call to
/// [`EcosystemAdapter::setup`]. Six are canonical `ISO_CODE_*` variables; the
/// other five are compatibility aliases for tools that predate iso-code.
///
/// Canonical variables:
///
/// - `ISO_CODE_PATH` — absolute path to the new worktree on disk.
/// - `ISO_CODE_BRANCH` — branch name exactly as passed to `create()` (never transformed).
/// - `ISO_CODE_REPO` — absolute path to the repository root (the source worktree).
/// - `ISO_CODE_NAME` — `creator_name` from [`Config`](crate::types::Config) (e.g. `"claude-squad"`).
/// - `ISO_CODE_PORT` — allocated port, or empty string if no port was leased.
/// - `ISO_CODE_UUID` — stable session UUID for the worktree's lifetime.
///
/// Compatibility aliases (set to the same values as their canonical counterparts):
///
/// - `CCMANAGER_WORKTREE_PATH` ↔ `ISO_CODE_PATH`
/// - `CCMANAGER_BRANCH_NAME` ↔ `ISO_CODE_BRANCH`
/// - `CCMANAGER_GIT_ROOT` ↔ `ISO_CODE_REPO`
/// - `WM_WORKTREE_PATH` ↔ `ISO_CODE_PATH`
/// - `WM_PROJECT_ROOT` ↔ `ISO_CODE_REPO`
///
/// In-process adapters read [`SetupContext::environment`]. Shell-out adapters
/// forward [`SetupEnvironment::as_pairs`] through [`std::process::Command::envs`].
/// Concurrent calls own separate values; the process environment is unchanged.
pub trait EcosystemAdapter: Send + Sync {
    /// Name used in `state.json` and log messages (e.g. `"default"`, `"shell-command"`, `"pnpm"`).
    fn name(&self) -> &str;

    /// Return `true` if this adapter should run for the given worktree path.
    ///
    /// Called during auto-detection. Inspect `package.json`, `Cargo.toml`,
    /// `pyproject.toml`, or whatever marker files identify the ecosystem.
    fn detect(&self, worktree_path: &Path) -> bool;

    /// Set up the environment in the new worktree.
    ///
    /// `worktree_path` is the newly-created worktree; `source_worktree` is
    /// the repository root the worktree was spawned from (used for copying
    /// `.env` files and other un-tracked state that needs to cross over).
    /// `ctx` carries per-call options from [`CreateOptions`](crate::types::CreateOptions)
    /// that the adapter must respect, including
    /// [`SetupContext::reflink_mode`] and [`SetupContext::environment`].
    ///
    /// All 11 environment variables listed in the trait-level doc comment
    /// are available in the context; they are never set in the process environment.
    fn setup(
        &self,
        worktree_path: &Path,
        source_worktree: &Path,
        ctx: &SetupContext,
    ) -> Result<(), WorktreeError>;

    /// Clean up adapter-managed resources when the worktree is deleted.
    ///
    /// Called before `git worktree remove` so the adapter can still inspect
    /// files it owns. Failures are logged but do not propagate — a broken
    /// teardown must not strand a worktree on disk.
    fn teardown(&self, worktree_path: &Path) -> Result<(), WorktreeError>;

    /// Optionally transform the branch name before use.
    ///
    /// Default: identity (no transformation). The core library NEVER calls
    /// this internally. Only adapters that opt in use it.
    fn branch_name(&self, input: &str) -> String {
        input.to_string()
    }
}

/// Per-call context passed to [`EcosystemAdapter::setup`] alongside the
/// worktree paths.
///
/// Carries options from [`CreateOptions`](crate::types::CreateOptions) and
/// [`AttachOptions`](crate::types::AttachOptions) that the adapter must honor
/// (e.g. [`ReflinkMode`] for file-copying adapters). New per-call options
/// are added as fields here — not as new method parameters — so the trait
/// signature stays stable as the caller's needs evolve.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SetupContext {
    /// Copy-on-Write mode for any file-copying the adapter performs.
    /// Mirrors [`CreateOptions::reflink_mode`](crate::types::CreateOptions::reflink_mode).
    pub reflink_mode: ReflinkMode,
    /// Owned setup values supplied by Manager for this call only.
    /// Direct callers may supply their own values; a default context has none.
    pub environment: Option<SetupEnvironment>,
}

impl SetupContext {
    /// Construct a `SetupContext` with an explicit reflink mode.
    pub fn new(reflink_mode: ReflinkMode) -> Self {
        Self {
            reflink_mode,
            environment: None,
        }
    }

    /// Supply an owned environment without changing process-wide variables.
    pub fn with_environment(mut self, environment: SetupEnvironment) -> Self {
        self.environment = Some(environment);
        self
    }
}

/// Values supplied into the environment before calling [`EcosystemAdapter::setup`].
///
/// Built by the `Manager` from the in-flight [`WorktreeHandle`](crate::types::WorktreeHandle)
/// and carried in [`SetupContext::environment`]. Shell adapters explicitly pass
/// [`SetupEnvironment::as_pairs`] to children. Keeping the mapping in one
/// place guarantees the canonical and compatibility names stay in sync.
#[derive(Debug, Clone)]
pub struct SetupEnvironment {
    pub path: String,
    pub branch: String,
    pub repo: String,
    pub name: String,
    pub port: String,
    pub uuid: String,
}

impl SetupEnvironment {
    /// Flatten to the 11 `(key, value)` pairs documented on [`EcosystemAdapter`].
    pub fn as_pairs(&self) -> [(&'static str, &str); 11] {
        [
            ("ISO_CODE_PATH", &self.path),
            ("ISO_CODE_BRANCH", &self.branch),
            ("ISO_CODE_REPO", &self.repo),
            ("ISO_CODE_NAME", &self.name),
            ("ISO_CODE_PORT", &self.port),
            ("ISO_CODE_UUID", &self.uuid),
            ("CCMANAGER_WORKTREE_PATH", &self.path),
            ("CCMANAGER_BRANCH_NAME", &self.branch),
            ("CCMANAGER_GIT_ROOT", &self.repo),
            ("WM_WORKTREE_PATH", &self.path),
            ("WM_PROJECT_ROOT", &self.repo),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_vars_as_pairs_contains_all_11_keys() {
        let env = SetupEnvironment {
            path: "/tmp/wt".to_string(),
            branch: "feature".to_string(),
            repo: "/tmp/repo".to_string(),
            name: "test".to_string(),
            port: "3100".to_string(),
            uuid: "uuid-1".to_string(),
        };
        let keys: Vec<&str> = env.as_pairs().iter().map(|(k, _)| *k).collect();
        assert_eq!(keys.len(), 11);
        for expected in [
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
        ] {
            assert!(keys.contains(&expected), "missing env key: {expected}");
        }
    }

    #[test]
    fn compatibility_aliases_mirror_canonical_values() {
        let env = SetupEnvironment {
            path: "/abs/wt".to_string(),
            branch: "b".to_string(),
            repo: "/abs/repo".to_string(),
            name: "n".to_string(),
            port: String::new(),
            uuid: "u".to_string(),
        };
        let m: std::collections::HashMap<&str, &str> = env.as_pairs().into_iter().collect();
        assert_eq!(m["CCMANAGER_WORKTREE_PATH"], m["ISO_CODE_PATH"]);
        assert_eq!(m["CCMANAGER_BRANCH_NAME"], m["ISO_CODE_BRANCH"]);
        assert_eq!(m["CCMANAGER_GIT_ROOT"], m["ISO_CODE_REPO"]);
        assert_eq!(m["WM_WORKTREE_PATH"], m["ISO_CODE_PATH"]);
        assert_eq!(m["WM_PROJECT_ROOT"], m["ISO_CODE_REPO"]);
    }

    #[test]
    fn context_owns_values_without_changing_process_environment() {
        let before = std::env::var_os("ISO_CODE_PATH");
        let context = SetupContext::default().with_environment(SetupEnvironment {
            path: "/tmp/other".into(),
            branch: "b".into(),
            repo: "/tmp/repo".into(),
            name: "n".into(),
            port: String::new(),
            uuid: "u".into(),
        });
        let cloned = context.clone();
        assert_eq!(context.environment.as_ref().unwrap().path, "/tmp/other");
        drop(context);
        assert_eq!(cloned.environment.as_ref().unwrap().path, "/tmp/other");
        drop(cloned);
        assert_eq!(std::env::var_os("ISO_CODE_PATH"), before);
    }
}
