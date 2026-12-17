# Security Policy

## Supported Versions

Security fixes and hardening updates are provided for the current `0.2.x` release series:

| Version | Supported |
| :--- | :--- |
| `0.2.x` | Yes |
| `< 0.2.0` | No |

---

## Security Architecture

AgentGithub (`agh`) coordinates autonomous AI coding agents operating over local Git repositories, MCP stdio channels, and verification test suites. The workspace enforces defense-in-depth boundaries across every crate:

### 1. Workspace-Wide Memory Safety (`#![forbid(unsafe_code)]`)

- Every crate in the Cargo workspace inherits `[workspace.lints.rust] unsafe_code = "forbid"`, guaranteeing zero `unsafe` blocks across `agh-core`, `agh-intent`, `agh-verify`, `agh-mcp`, and `agh-cli`.

### 2. Clean-Room Verification Isolation (`agh-verify`)

- **Admin-Isolated Verification Suite (`refs/agh/verify/suite`)**: Immutable verification commands and overlay test files are stored under `refs/agh/verify/suite` outside the working tree. Only `ActorRole::Admin` can register or inspect the suite, and `GateReport` emits a redacted summary (check name, pass/fail status, exit code, duration) without leaking overlay script source code or raw command stdout/stderr to agents.
- **Environment Secret Scrubbing (`env_clear()`)**: Each clean-room verification command executes via `Command::env_clear()` with isolated temporary `HOME` and `TMPDIR` directories, null stdio (`Stdio::null()`), dedicated Unix process-group timeout termination, and a minimal allowlist (`PATH`, `LANG`, `LC_ALL`, `LC_CTYPE`, `RUSTUP_HOME`, `CARGO_HOME`). Host credentials such as `GH_TOKEN`, `GITHUB_TOKEN`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, and cloud provider tokens are stripped before candidate code runs.
- **Fail-Closed Symlink-Escape Guard**: After materializing the candidate merged tree via `git merge-tree --write-tree` and `git archive`, `apply_immutable_overlays` validates every overlay relative path (rejecting empty paths, NUL bytes, backslashes, absolute roots, and `..` components), checks every ancestor component via `fs::symlink_metadata`, and verifies canonical parent containment inside the clean-room `TempDir`. If a candidate branch plants a symlink along an overlay path to redirect writes outside the sandbox, verification fails closed immediately.

### 3. Git Option-Injection & Path Traversal Guards (`agh-core`, `agh-intent`, `agh-mcp`)

- **Git Argument Validation**: User- and agent-supplied refs, branch names, and object specs are checked by `validate_git_ref_arg`, rejecting empty strings, leading dashes (`-` / `--output=...` option injection), and ASCII control characters (`0x00..0x1f`, `0x7f`).
- **Canonical Scope Normalization**: `workspace_claim` and `ChangeIntent` resource paths reject absolute paths, `..` traversal segments, and NUL bytes while normalizing redundant separators (`././src//lib.rs` -> `src/lib.rs`) so equivalent file claims cannot bypass write-lock serialization.

### 4. MCP Stdio Transport & Role Hardening (`agh-mcp`)

- **Bounded 4 MiB Frame Reader (`MAX_STDIO_LINE_BYTES`)**: The stdio JSON-RPC 2.0 server enforces a hard 4 MiB ceiling per newline-delimited frame, draining oversized inputs safely and returning a structured `-32600` error without unbounded memory allocation or server crash.
- **Monotonic MCP Role Pinning**: An MCP server started with `--role triage`, `--role coding`, or `--role review` pins its phase for the lifetime of the process and rejects phase-escalation attempts via `initialize` parameters (`-32602`). A server started with `--role all` permits at most one initial narrowing transition and blocks any subsequent widening or lateral phase switch.

### 5. Lifecycle Hook Safeguards (`agh-core`)

- **Dangerous Environment Key Blocking**: Hook execution strips high-risk loader and shell injection overrides (`LD_PRELOAD`, `LD_LIBRARY_PATH`, `DYLD_INSERT_LIBRARIES`, `BASH_ENV`, `ENV`) from static hook `env` maps and applies authoritative `AGH_*` metadata variables last so they cannot be spoofed.
- **`max_rounds` Circuit Breaker**: Persistent per-`(event, entity_id)` round tracking in `.git/agh/hook_rounds.json` (guarded by exclusive `FileLock`) halts runaway agent review/hook loops once `max_rounds` is exceeded.

---

## Threat Model Note

`agh verify gate` isolates environment variables, working directories, and immutable test overlays to prevent agent test-tampering and accidental secret exposure during local verification. It is **not** an OS kernel or VM sandbox: when evaluating untrusted third-party code, run `agh` inside a dedicated container or virtual machine.

---

## Reporting a Vulnerability

Please **do not** open a public GitHub Issue for undisclosed security vulnerabilities.

Instead, report vulnerabilities privately through **[GitHub Private Vulnerability Reporting](https://github.com/deshihito/AgentGithub/security/advisories/new)** on `deshihito/AgentGithub`.

When submitting a report, please include:
1. Affected `agh` version or commit SHA and operating system.
2. Minimal reproduction steps or proof-of-concept commands.
3. Expected security boundary vs. observed behavior and impact assessment.

We aim to acknowledge new vulnerability reports within **72 hours** and coordinate a tested patch and advisory release as quickly as possible.
