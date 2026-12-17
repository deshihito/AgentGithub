# AgentGithub (`agh`)

**[English](./README.md) | [日本語](./README.ja.md) | [Security Policy](./SECURITY.md)**

**Local-first, Git-native forge (`MCP × CLI`) built for autonomous and multi-agent coding workflows.**

AgentGithub (`agh`) brings GitHub-compatible Issues, worktree-isolated Pull Requests, pre-write file/symbol lease coordination, headless `git merge-tree` conflict replay, Admin-isolated clean-room verification gates, and single-commit upstream PR promotion directly into your local Git object store (`refs/agh/*`).

---

## Why AgentGithub?

- **100% Git-Native (`refs/agh/*`), Zero Working-Tree Pollution**: Issues, Pull Requests, reviews, `ChangeIntent` leases, 3-tier reasoning checkpoints, verification suites, and conflict lineage are stored as immutable Git objects under `refs/agh/*` with a rebuildable `redb` index at `.git/agh/cache.redb`—zero external daemons, zero SQLite servers, and zero untracked clutter in `git status` or `git log`.
- **Zero GitHub API Rate Limits**: Run dozens of parallel coding and review loops at local disk speed without burning GitHub REST/GraphQL quotas or exposing intermediate agent trial commits on public PR timelines.
- **Token-Disciplined Phase-Scoped MCP (`<= 1,500` Schema Tokens)**: Exposes at most 8 compact JSON-RPC 2.0 stdio primitives—and narrows tool exposure per agent phase (`triage`, `coding`, `review`)—preserving context window budget while enforcing monotonic least privilege.
- **Headless `git merge-tree` Conflict Replay & Wave Planning**: Speculatively tests pairwise and batch PR merges in memory (`agh verify replay-all`) without touching any working tree, and schedules low-risk parallel execution waves (`agh plan-queue`) from historical conflict lineage.
- **Admin-Isolated Clean-Room Verification Gate (`refs/agh/verify/suite`)**: Stops reward hacking (agents weakening tests to pass CI). `agh verify gate` computes the merged tree in memory, extracts it into a fresh sandbox with cleared environment secrets (`env_clear()`), overlays immutable Admin-registered tests, and returns a redacted pass/fail report.
- **Single-Commit Upstream Promotion (`agh promote`)**: Keeps multi-round agent exploration local, then squashes a verified local PR into a single clean commit with a structured verification summary and opens an upstream GitHub PR via `gh`.

---

## Let Your AI Agent Install & Configure `agh`

Paste the prompt below into **Claude Code**, **Codex**, **Cursor**, or **Gemini CLI**:

```text
Install and configure AgentGithub (`agh`) in this repository:
1. If `agh` is not on PATH, download the latest prebuilt release binary from `deshihito/AgentGithub` via `gh release download --repo deshihito/AgentGithub` (or build from source with `cargo install --git https://github.com/deshihito/AgentGithub agh-cli`) and verify with `agh --version`.
2. Initialize the local Git-native forge in this repository without modifying tracked files:
   `agh init`
3. Generate the MCP server configuration for your client and role (`coding` by default):
   - Claude Code: `agh setup --client claude-code --role coding`
   - Cursor (`.cursor/mcp.json`): `agh setup --client cursor --role coding`
   - Codex (`.codex/config.toml`): `agh setup --client codex --role coding`
   - Gemini CLI (`.gemini/settings.json`): `agh setup --client gemini --role coding`
4. Optionally scaffold local lifecycle hooks with a 3-round circuit breaker:
   `agh setup --hooks-example > .git/agh/hooks.toml`
5. Run `agh status` to confirm initialization.
```

---

## Manual Installation

### Option 1: Prebuilt Binaries (GitHub Releases)

Prebuilt archives with `SHA256SUMS.txt` are published for Linux (`x86_64-unknown-linux-gnu`), macOS Apple Silicon (`aarch64-apple-darwin`), and Windows (`x86_64-pc-windows-msvc`):

```bash
# Linux (x86_64)
TAG="$(gh release view --repo deshihito/AgentGithub --json tagName -q .tagName)"
gh release download "$TAG" --repo deshihito/AgentGithub \
  --pattern "agh-${TAG}-x86_64-unknown-linux-gnu.tar.gz" --pattern "SHA256SUMS.txt"
grep "x86_64-unknown-linux-gnu" SHA256SUMS.txt | sha256sum -c -
tar -xzf "agh-${TAG}-x86_64-unknown-linux-gnu.tar.gz"
install -m 0755 agh ~/.local/bin/agh

# macOS (Apple Silicon)
TAG="$(gh release view --repo deshihito/AgentGithub --json tagName -q .tagName)"
gh release download "$TAG" --repo deshihito/AgentGithub \
  --pattern "agh-${TAG}-aarch64-apple-darwin.tar.gz" --pattern "SHA256SUMS.txt"
grep "aarch64-apple-darwin" SHA256SUMS.txt | shasum -a 256 -c -
tar -xzf "agh-${TAG}-aarch64-apple-darwin.tar.gz"
install -m 0755 agh /usr/local/bin/agh
```

### Option 2: Build from Source (`cargo`)

Requires **Rust 1.85+** (Edition 2024) and **Git 2.38+** (`git merge-tree --write-tree`):

```bash
cargo install --git https://github.com/deshihito/AgentGithub agh-cli
```

---

## 60-Second Quick Start

```bash
# 1. Initialize .git/agh/config.toml & refs/agh/meta/init (zero working-tree changes)
agh init

# 2. Connect your AI coding client to the phase-scoped MCP server
agh setup --client claude-code --role coding
# Or write .cursor/mcp.json, .codex/config.toml, .gemini/settings.json, or .git/agh/hooks.toml:
#   agh setup --client cursor --role coding > .cursor/mcp.json
#   agh setup --hooks-example > .git/agh/hooks.toml

# 3. Create a local Git-native Issue (refs/agh/issues/1)
agh issue create --title "Add token-bucket limiter" --body "Enforce per-route limits" --label "feat"

# 4. Open a worktree-isolated local Pull Request (refs/agh/prs/1)
git checkout -b feat/rate-limiter
# ... make & commit changes on feat/rate-limiter ...
agh pr create --title "feat: token-bucket rate limiter" --head feat/rate-limiter --base main --issue 1

# 5. Register an immutable clean-room verification suite & run the gate
agh verify register-suite --name "workspace-tests" --cmd "cargo test --workspace"
agh verify gate feat/rate-limiter --base main

# 6. Review and merge locally (or promote upstream to GitHub as a single squashed commit)
agh pr review 1 --approve --body "Clean-room gate passed"
agh promote 1 --dry-run   # Omit --dry-run to push squashed branch & open upstream GitHub PR via gh
agh pr merge 1 --squash --delete-branch
```

---

## Phase-Scoped MCP Server (`<= 1,500` Schema Tokens)

Start the newline-delimited JSON-RPC 2.0 MCP server over stdio with `agh mcp serve --role <role>`:

| Role (`--role`) | Exposed MCP Primitives | Intended Agent Persona |
| :--- | :--- | :--- |
| `triage` | `issue_list`, `issue_get`, `issue_mutate` | Planner / backlog decomposition agent |
| `coding` | `issue_get`, `workspace_claim`, `pr_upsert`, `pr_inspect` | Implementation agent claiming path/symbol leases and updating branches |
| `review` | `issue_get`, `pr_inspect`, `pr_review`, `pr_integrate` | Reviewer / merge-gate agent (auto-enforces clean-room gate when registered) |
| `all` | All 8 primitives above | Single-agent local workflow (`<= 1,500` total schema tokens) |

Role pinning is monotonic: an MCP server launched with `--role triage`, `--role coding`, or `--role review` rejects runtime phase escalation during `initialize`.

---

## CLI Command Reference

All commands accept `--repo-path <PATH>` to target any local Git repository.

| Command | Subcommands / Flags | Description |
| :--- | :--- | :--- |
| `agh status` | — | Print version, repository root, initialization state, and local Issue/PR counts |
| `agh init` | `[--default-branch <NAME>] [--force]` | Initialize `.git/agh/config.toml` and `refs/agh/meta/init` |
| `agh setup` | `--client <claude-code\|cursor\|codex\|gemini\|mcp-json> [--role <ROLE>] [--bin <PATH>]` or `--hooks-example` | Print ready-to-paste MCP client configurations or a `.git/agh/hooks.toml` template |
| `agh issue` | `create`, `list`, `view`, `comment`, `edit`, `close`, `reopen` | `gh issue`-compatible local Issue management (`--json` supported) |
| `agh pr` | `create`, `list`, `view`, `diff`, `review`, `merge`, `close` | `gh pr`-compatible local PR lifecycle with managed Git worktree cleanup |
| `agh verify` | `replay`, `replay-all`, `register-suite`, `gate`, `contracts` | Headless `git merge-tree` conflict replay, clean-room test gate, and contract checks |
| `agh plan-queue` | `[--base <BRANCH>] [--threshold <0.0..1.0>] [--json]` | Partition open PRs into low-risk parallel execution waves |
| `agh lineage` | `export` | Export conflict and verification lineage records (`refs/agh/lineage/*`) as JSONL |
| `agh context` | `checkpoint`, `list`, `retrieve` | Record and query 3-tier (`roadmap`, `summary`, `trace`) reasoning checkpoints |
| `agh rewind` | `<BRANCH> <CHECKPOINT_ID>` | Atomically rewind both Git branch `HEAD` and reasoning context to a checkpoint |
| `agh hooks` | `run <EVENT> --entity <ID> [--json]` | Dispatch local `.git/agh/hooks.toml` hooks with `max_rounds` circuit breaking |
| `agh sync` | `issues [--state <open\|closed\|all>] [-R <OWNER/REPO>]` | Import upstream GitHub Issues idempotently into `refs/agh/issues/*` |
| `agh promote` | `<PR_NUMBER> [--remote <NAME>] [--branch <NAME>] [--base <BRANCH>] [--draft] [--dry-run]` | Squash a local PR into a single commit and open an upstream GitHub PR via `gh` |
| `agh mcp` | `serve [--role <triage\|coding\|review\|all>]` | Run the phase-scoped JSON-RPC 2.0 MCP server over stdio |
| `agh doctor` | `[--rebuild-index]` | Incrementally sync or deterministically rebuild `.git/agh/cache.redb` from `refs/agh/*` |

---

## Workspace Architecture

| Crate | Responsibility |
| :--- | :--- |
| `crates/agh-core` | Git plumbing ledger (`refs/agh/*`), `redb` derived cache, compact token formatter, 3-tier GCC reasoning context, and `max_rounds` hook engine |
| `crates/agh-intent` | `ChangeIntent` pre-write admission (`independent` vs. `serialize`), dynamic scope promotion, monotonic fencing tokens, and Git worktree lifecycle |
| `crates/agh-verify` | Headless `git merge-tree` replay, Admin-isolated clean-room verification harness (`refs/agh/verify/suite`), Layer 2 contract collision scanner, and lineage risk predictor |
| `crates/agh-mcp` | Phase-scoped stdio MCP server (`<= 1,500` schema tokens, 4 MiB bounded frame reader, automatic merge-gate enforcement) |
| `crates/agh-cli` | Unified `agh` binary (`init`, `setup`, `issue`, `pr`, `verify`, `plan-queue`, `lineage`, `context`, `rewind`, `hooks`, `sync`, `promote`, `mcp`, `doctor`) |

---

## Limitations & Verification Guidance (`agh verify contracts`)

`agh verify contracts <base_ref> <branch_a> <branch_b>` provides a fast, zero-external-dependency lexical and structural signature scanner across **Rust** (`.rs`), **Python** (`.py`), and **TypeScript** (`.ts`, `.tsx`, `.mts`, `.cts`) using 64-bit FNV-1a normalized signature hashing. It is designed as an ultra-fast pre-flight filter to surface cross-branch public symbol removals, signature mutations, and call-site arity mismatches across disjoint files—not as a full semantic type-checker, trait solver, or macro expander.

For authoritative compiler, type-checker, and test-suite guarantees before merging or promoting agent code, always pair `agh verify contracts` with the clean-room **`agh verify gate`**.

---

## Security & License

See [SECURITY.md](./SECURITY.md) for supported versions, clean-room isolation architecture, and private vulnerability reporting instructions.

Licensed under the **MIT License**.
