# iso-code

**Safe git worktree lifecycle management for AI coding agents.**

iso-code is a Rust library + CLI + MCP server that solves documented data-loss bugs
in Claude Code, Cursor, Claude Squad, OpenCode, and VS Code Copilot by providing a
shared, battle-tested worktree management foundation.

## Problem

Every major AI coding orchestrator independently implements worktree management and
each has critical bugs:
- Silent data loss (unmerged commits deleted without warning)
- Unbounded resource consumption (hundreds of orphaned worktrees)
- Nested worktree creation after context compaction
- git-crypt corruption on worktree creation

iso-code fixes all of these with a single shared library.

## Installation

```toml
[dependencies]
iso-code = "0.2"
```

Default features `lifecycle` (`attach`, `delete`, `gc`) and `adapters`
(`DefaultAdapter`, `ShellCommandAdapter`) can be turned off with
`default-features = false` when only creation and the owned-worktree profile
are needed. Either default feature enables the optional `copy` helpers for
reflink-aware copying.

CLI:
```text
cargo install iso-code-cli
```

## Basic Usage

```rust,no_run
use iso_code::{Manager, Config, CreateOptions, DeleteOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mgr = Manager::new("/path/to/repo", Config::default())?;

    // Create a worktree
    let (handle, _) = mgr.create("feature/my-branch", "/path/to/worktree", CreateOptions::default())?;

    // List all worktrees
    let worktrees = mgr.list()?;

    // Delete safely (runs 5-step unmerged commit check)
    mgr.delete(&handle, DeleteOptions::default())?;

    // GC orphaned worktrees (dry_run = true by default)
    let report = mgr.gc(Default::default())?;
    Ok(())
}
```

## CLI

```bash
wt list
wt create feature/my-branch /path/to/worktree
wt delete /path/to/worktree
wt hook --stdin-format claude-code   # Claude Code hook integration
```

## MCP Server Configuration

### Claude Code (`~/.claude/claude_desktop_config.json`)

```json
{
  "mcpServers": {
    "iso-code": {
      "command": "iso-code-mcp",
      "args": []
    }
  }
}
```

### Cursor (`.cursor/mcp.json`)

```json
{
  "mcpServers": {
    "iso-code": {
      "command": "iso-code-mcp"
    }
  }
}
```

### VS Code Copilot (`.vscode/mcp.json`)

```json
{
  "servers": {
    "iso-code": {
      "type": "stdio",
      "command": "iso-code-mcp"
    }
  }
}
```

### OpenCode (`opencode.json`)

```json
{
  "mcp": {
    "servers": {
      "iso-code": {
        "type": "local",
        "command": ["iso-code-mcp"]
      }
    }
  }
}
```

## Claude Code Hook Integration

Add to your Claude Code config:

```json
{
  "hooks": {
    "WorktreeCreate": "wt hook --stdin-format claude-code --setup"
  }
}
```

## Safety Guarantees

- Never deletes branches with unmerged commits (5-step check)
- Never leaves a partial worktree after a successful `git worktree add`; never recursively removes a path after a failed one, since another owner may have created it
- Never corrupts git-crypt repos (post-create verification)
- Never creates nested worktrees (bidirectional path check)
- Never evicts locked worktrees (unconditional protection)
- State.json is crash-safe (atomic write via tmp + fsync + rename + directory fsync) and fails closed: corrupt state is an error and its bytes are kept
- Setup values are passed to adapters in `SetupContext`, never through the process environment, so concurrent managers don't race

## Owned Worktrees (Unix)

`Manager::create_owned` and the `restricted` module serve applications that
must prove who owns each worktree before changing it. The caller captures an
`OwnerIntent` (session and project IDs plus the identities of its data
directory, the repository root and the Git common directory) and holds the
repository's common operation lock. The worktree is created locked, with no
setup, ports, sweeps or rollback deletion, and every later operation
(`retained_entry`, `with_owned_locked_checked`, `forget_cleaned`, ...) is
checked against the stored owner record. State reads are bounded and never
follow symbolic links.

The on-disk names (`atlas-iso`, `atlas-operation.lock`, the `atlas_owner`
record and `atlas/<session id>` branches) come from the first application
that embeds this profile and stay fixed for existing repositories.

## License

Licensed under either of Apache License 2.0 or MIT License at your option.
