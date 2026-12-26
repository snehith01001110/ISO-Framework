# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `Manager::check_owned_disk` and `Manager::create_owned_checked` (Unix): an
  owner checks the aggregate disk limit before it takes its own lock.

### Changed

- The aggregate disk limit no longer reads the worktrees' files when the whole
  filesystem's use is within `disk_threshold_percent`, and reads them with
  several threads when it must.

## [0.2.0] - 2026-10-16

### Added

- Owned-worktree profile (Unix): `Manager::create_owned` and the `restricted`
  module, where the embedding application records who owns each worktree and
  every change is checked against that record.
- `StateLock::acquire_existing` and `StateLock::acquire_existing_checked`,
  which never create the lock's parent and validate the caller's directory
  identity around every attempt.
- `SetupEnvironment`, carried in `SetupContext::environment`.
- Default-on Cargo features `lifecycle` (`Manager::attach`, `delete` and `gc`)
  and `adapters` (`DefaultAdapter`, `ShellCommandAdapter`). Embedders that
  only create owned worktrees can turn default features off.

### Changed

- Setup values are passed to adapters in `SetupContext` instead of being set
  in the process environment; `ShellCommandAdapter` forwards them explicitly.
  `SetupContext` is `Clone` rather than `Copy`.
- Corrupt or unreadable `state.json` is an error (`StateCorrupted`); its bytes
  are kept instead of being moved aside and replaced with empty state.
- `list()` and `create()` propagate state read errors, and `create()` returns
  failures to persist its Creating or Active entry instead of warning.
- On macOS, delete removes `.DS_Store` files before the dirty check and again
  before `git worktree remove`.

### Fixed

- A failed `git worktree add` no longer recursively removes the target path.
- Permanent lock open/write and flock errors are returned instead of being
  reported as lock contention.
- The state directory is fsynced after the atomic rename.
- A race when two managers ran adapter setup concurrently.

## [0.1.1] - 2026-04-18

## [0.1.0] - 2026-04-16

### Added

- Initial release.
- Core `Manager` API for worktree lifecycle management (create, delete, list, attach, gc).
- 7 pre-create safety guards (branch checkout, disk space, worktree limit, nesting, network FS, git-crypt, aggregate disk).
- 5-step unmerged commit check on delete (local, remote, merge-base, merge-tree, squash-merge detection).
- Crash-safe state persistence via atomic write (tmp + fsync + rename).
- Advisory file locking with 4-factor stale detection.
- Port lease allocation with deterministic hashing.
- Cross-platform file copying with reflink/CoW support.
- `iso-code-cli` (`wt`) binary with Claude Code hook integration.
- `iso-code-mcp` stdio JSON-RPC 2.0 server with annotated MCP tool definitions.
- CI with clippy enforcement and nightly stress test gates.

[Unreleased]: https://github.com/snehith01001110/ISO-Framework/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/snehith01001110/ISO-Framework/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/snehith01001110/ISO-Framework/releases/tag/v0.1.1
[0.1.0]: https://github.com/snehith01001110/ISO-Framework/releases/tag/v0.1.0
