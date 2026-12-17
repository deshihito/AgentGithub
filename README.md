# AgentGithub (`agh`)

Local-first, Git-native, agent-optimized GitHub-compatible forge (**MCP × CLI**).

## Architecture

AgentGithub stores all issues, pull requests, change intents, verification suites, reasoning checkpoints, and conflict lineage graphs directly inside Git objects under `refs/agh/*`—with zero external database, zero daemon servers, and zero pollution of `git log` or the working tree.

### Workspace Crates
- `crates/agh-core`: Git-object ledger (`refs/agh/*`), `redb` derived index cache, compact formatter, local event hooks, and 3-tier reasoning context (`agh rewind`).
- `crates/agh-intent`: `ChangeIntent` pre-write admission, dynamic scope promotion, monotonic fencing tokens, fail-closed scope guard, and isolated Git worktree lifecycle.
- `crates/agh-verify`: Pairwise speculative `git merge-tree` replay, clean-room immutable verification harness (`refs/agh/verify/*`), AST symbol/contract collision detector, and 3-way lineage risk predictor.
- `crates/agh-mcp`: Phase-scoped MCP stdio server (`<= 1,500` schema tokens across 8 primitives).
- `crates/agh-cli`: `gh`-compatible CLI (`agh init`, `agh issue`, `agh pr`, `agh promote`, `agh sync`, `agh mcp serve`).

## Quick Start

```bash
cargo build --workspace
cargo test --workspace
```
