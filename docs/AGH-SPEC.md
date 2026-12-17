# AGH-SPEC v0.1 — AgentGithub Open Storage & Protocol Specification

- **Status:** Draft Standard (`0.1.0`)
- **Scope:** Language-agnostic Git-native object model, ref namespace contract, event commit & trailer grammar, canonical JSON schemas, concurrency/CAS semantics, security role boundaries, MCP compact schema budget, and GitHub promotion mapping.
- **Normative Keywords:** The key words `MUST`, `MUST NOT`, `REQUIRED`, `SHALL`, `SHALL NOT`, `SHOULD`, `SHOULD NOT`, `RECOMMENDED`, `MAY`, and `OPTIONAL` in this document are to be interpreted as described in RFC 2119.

---

## 1. Design Principles

1. **Git-Native, Zero-Daemon Persistence:** All AgentGithub (`agh`) state MUST be stored as standard Git objects (blobs, trees, commits) reachable exclusively from the `refs/agh/*` ref namespace. Implementations MUST NOT require an external database or resident server process.
2. **Zero Working-Tree & Main-History Pollution:** Reading, writing, querying, or speculatively replaying `refs/agh/*` state MUST NOT modify the working tree, the Git index (`.git/index`), or branch commit histories under `refs/heads/*`.
3. **Event-Sourced Append-Only Ledger:** Every state transition on an entity is recorded as a Git commit whose parent is the previous commit of that ref (creating an immutable audit chain). Any local index (such as `.git/agh/index.redb`) is a strictly derived, discardable cache that MUST be reconstructible solely from `refs/agh/*`.
4. **Fail-Closed Determinism:** Conflicting concurrent writes, stale fencing tokens, or undeclared scope mutations MUST fail closed rather than silently overwriting state.

---

## 2. Ref Namespace Contract

All AgentGithub refs live under the reserved prefix `refs/agh/`. Implementations MUST ignore unknown sub-namespaces for forward compatibility.

| Ref Pattern | Cardinality | Tree Entry Path | Purpose |
| :--- | :--- | :--- | :--- |
| `refs/agh/issues/<number>` | 1 ref per Issue (`u64`, base-10, no leading zeros) | `event.json` | Append-only event chain and materialized state of Issue `#<number>`. |
| `refs/agh/prs/<number>` | 1 ref per PR (`u64`, base-10, no leading zeros) | `event.json` | Append-only event chain and materialized state of Pull Request `#<number>`. |
| `refs/agh/intents/<id>` | 1 ref per ChangeIntent (`[a-zA-Z0-9._-]+`) | `intent.json` | Active or historical declarative `ChangeIntent` lease and fencing state. |
| `refs/agh/verify/<suite>` | 1 ref per verification suite (`[a-zA-Z0-9._-]+`) | `suite.toml` or `suite.json` | Clean-room, admin-controlled immutable test/verification harness definitions. |
| `refs/agh/context/<id>` | 1 ref per checkpoint (`[a-zA-Z0-9._-]+`) | `checkpoint.json` | 3-tier GCC reasoning context checkpoint (`roadmap`, `commit_summary`, `ota_trace`). |
| `refs/agh/lineage/<id>` | 1 ref per pair/check (`[a-zA-Z0-9._-]+`) | `lineage.json` | 3-way speculative merge, structural conflict, and verification lineage record. |
| `refs/agh/meta/counters` | Singleton ref | `counters.json` | Monotonic allocation counters (`next_issue`, `next_pr`, `next_fencing_token`, etc.). |

### 2.1 Local Non-Replicated Runtime Directory (`.git/agh/`)

Files under `<git-common-dir>/agh/` are strictly local runtime state and MUST NOT be committed to `refs/heads/*`:

- `.git/agh/index.redb` — Derived fast-lookup index cache (rebuildable from `refs/agh/*`).
- `.git/agh/hooks.toml` — Local event hook subscriptions (`on_issue_created`, `on_pr_opened`, `on_pr_updated`, `on_review_submitted`).
- `.git/agh/hook_rounds.json` — Local circuit-breaker round counters (`max_rounds`, default `3`).
- `.git/agh/*.lock` — Advisory file locks (`flock`/`fd-lock`) for local serialization.

### 2.2 Identifier Grammar

- **Numeric entity IDs (`<number>`):** Unsigned 64-bit decimal integers starting at `1` (`^[1-9][0-9]*$`).
- **String entity IDs (`<id>`, `<suite>`):** Non-empty ASCII strings matching `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`. Implementations MUST reject path traversal segments (`..`), slashes (`/`), or NUL bytes.

---

## 3. Event Commit Structure & Git Trailers

Each state transition writes a Git blob containing canonical UTF-8 JSON, wraps it in a single-entry Git tree (`100644 blob <blob_oid>\t<filename>\n`), creates a Git commit via `git commit-tree` with the previous ref OID as its single parent (or no parent for the initial event), and atomically advances the ref.

### 3.1 Commit Message & Trailer Grammar

Commit messages MUST follow standard Git trailer syntax (a subject line, one blank line, and `Key: Value` trailers):

```text
<summary-line>

Agh-Event: <event-type>
Agh-Actor: <actor-id>
Agh-State: <state-value>
Agh-Fencing-Token: <u64>
```

#### Standard Trailers

| Trailer Key | Requirement | Value Format & Semantics |
| :--- | :--- | :--- |
| `Agh-Event` | **REQUIRED** | Machine-readable event kind, e.g., `issue.created`, `issue.updated`, `issue.closed`, `pr.opened`, `pr.updated`, `pr.reviewed`, `pr.merged`, `pr.closed`, `intent.admitted`, `intent.promoted`, `intent.released`, `verify.published`, `context.checkpoint`, `lineage.recorded`, `meta.counter_allocated`. |
| `Agh-Actor` | **REQUIRED** | Logical identity of the writer (e.g., `agent:codex-1`, `human:deshihito`, `system:verify`). |
| `Agh-State` | **OPTIONAL** (REQUIRED on Issue/PR transitions) | Post-transition lifecycle state (`OPEN`, `CLOSED`, `MERGED`, `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`). |
| `Agh-Fencing-Token` | **OPTIONAL** (REQUIRED on guarded Intent/PR writes) | Monotonic unsigned 64-bit decimal integer (`u64`) proving the writer holds the latest fencing epoch. |

Parsers MUST read trailers case-insensitively on keys (per `git interpret-trailers` conventions) and preserve unknown `Agh-*` trailers for forward compatibility.

---

## 4. Canonical JSON Payload Schemas

All JSON payloads MUST be UTF-8 encoded without BOM. Timestamps (`created_at`, `updated_at`, `lease_expires_at`) are unsigned 64-bit UNIX epoch seconds (`u64`). Fields marked `default` MAY be omitted on input and default to empty array/map or `false`/`null` as specified.

### 4.1 Enumerations

- **`IssueState`**: `"OPEN"` | `"CLOSED"`
- **`PrState`**: `"OPEN"` | `"MERGED"` | `"CLOSED"`
- **`ReviewDecision`**: `"APPROVED"` | `"CHANGES_REQUESTED"` | `"COMMENTED"`
- **`AccessMode`**: `"read"` | `"write"` | `"extend"` | `"delete"` | `"rename"`
- **`AdmissionDecision`**: `"independent"` | `"compatible_overlap"` | `"contract_dependency"` | `"parallel_with_constraint"` | `"notify_on_change"` | `"serialize"` | `"reject"`

### 4.2 `Comment`

```json
{
  "id": 1,
  "author": "agent:reviewer-1",
  "body": "Please guard empty input.",
  "created_at": 1734400000,
  "path": "crates/agh-core/src/hooks.rs",
  "line": 42,
  "resolved": false
}
```

| Field | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `id` | `u64` | Yes | Unique within parent entity. |
| `author` | `string` | Yes | Actor identifier. |
| `body` | `string` | Yes | Markdown or plain text content. |
| `created_at` | `u64` | Yes | UNIX epoch seconds. |
| `path` | `string` | No | Omitted when `null`; repository-relative path for inline review comments. |
| `line` | `u32` | No | Omitted when `null`; 1-indexed line number. |
| `resolved` | `bool` | Default `false` | Whether the review thread is resolved. |

### 4.3 `Issue` (`refs/agh/issues/<number>`)

```json
{
  "number": 12,
  "title": "[Phase 2-3] Local Event Hook Engine",
  "body": "Implement local hooks with max_rounds circuit breaker.",
  "state": "OPEN",
  "author": "human:deshihito",
  "labels": ["phase-2", "core"],
  "assignees": ["agent:worker-12"],
  "comments": [],
  "upstream_number": 12,
  "created_at": 1734400000,
  "updated_at": 1734400100
}
```

| Field | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `number` | `u64` | Yes | Matches `<number>` in ref name. |
| `title` | `string` | Yes | Issue title. |
| `body` | `string` | Yes | Issue description. |
| `state` | `IssueState` | Yes | `"OPEN"` or `"CLOSED"`. |
| `author` | `string` | Yes | Creator identity. |
| `labels` | `string[]` | Default `[]` | Unordered or sorted label tags. |
| `assignees` | `string[]` | Default `[]` | Assigned actors. |
| `comments` | `Comment[]` | Default `[]` | Chronological comments. |
| `upstream_number` | `u64` | No | Omitted when `null`; mapped GitHub Issue number after promotion/sync. |
| `created_at` | `u64` | Yes | UNIX epoch seconds. |
| `updated_at` | `u64` | Yes | UNIX epoch seconds. |

### 4.4 `PrReview` & `PullRequest` (`refs/agh/prs/<number>`)

```json
{
  "number": 30,
  "title": "[Phase 2-3] Local Event Hook Engine",
  "body": "Closes #12",
  "state": "OPEN",
  "author": "agent:worker-12",
  "base_branch": "main",
  "head_branch": "feat/phase-2-3-hooks",
  "base_oid": "0123456789abcdef0123456789abcdef01234567",
  "head_oid": "fedcba9876543210fedcba9876543210fedcba98",
  "worktree_path": ".git/agh/worktrees/pr-30",
  "linked_issue": 12,
  "labels": ["phase-2"],
  "reviews": [
    {
      "id": 1,
      "author": "agent:reviewer-1",
      "decision": "APPROVED",
      "body": "All checks pass.",
      "created_at": 1734400200,
      "inline_comments": []
    }
  ],
  "comments": [],
  "conflict_peers": [],
  "created_at": 1734400000,
  "updated_at": 1734400200
}
```

### 4.5 `ChangeIntent` (`refs/agh/intents/<id>`)

`ResourceRef` uses an internally tagged union (`"kind"`):

- `{"kind": "file", "path": "crates/agh-core/src/hooks.rs"}`
- `{"kind": "region", "path": "crates/agh-core/src/hooks.rs", "range": {"start": 10, "end": 45}}` (1-indexed, inclusive; two ranges `a`, `b` overlap iff `a.start <= b.end && b.start <= a.end`)
- `{"kind": "symbol", "path": "crates/agh-core/src/hooks.rs", "qualified_name": "HookEngine::dispatch"}`
- `{"kind": "contract", "symbol": "HookEngine::dispatch", "signature_hash": "sha256:..."}`

Each `ScopeOperation` has `{"mode": AccessMode, "resource": ResourceRef}`.

```json
{
  "id": "intent-21",
  "owner": "agent:worker-21",
  "task": "Author AGH-SPEC v0.1 and E2E benchmark suite",
  "base_commit": "0123456789abcdef0123456789abcdef01234567",
  "version": 1,
  "fencing_token": 7,
  "committed_ops": [
    {"mode": "write", "resource": {"kind": "file", "path": "docs/AGH-SPEC.md"}}
  ],
  "contingent_ops": [],
  "dependencies": [],
  "stale": false,
  "lease_expires_at": 1734403600,
  "metadata": {}
}
```

### 4.6 `ContextCheckpoint` (`refs/agh/context/<id>`)

```json
{
  "id": "ctx-001",
  "branch": "feat/phase-4-4-spec-bench",
  "commit_oid": "0123456789abcdef0123456789abcdef01234567",
  "roadmap": "Phase 4-4 open spec + benchmark",
  "commit_summary": "Drafted ref contract and schemas",
  "ota_trace": "OBSERVE -> THINK -> ACT trace summary",
  "pr_snapshot": 30,
  "created_at": 1734400300
}
```

### 4.7 `LineageRecord` (`refs/agh/lineage/<id>`)

```json
{
  "id": "lin-30-31",
  "base_oid": "0123456789abcdef0123456789abcdef01234567",
  "head_a": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "head_b": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  "pr_a": 30,
  "pr_b": 31,
  "authored_files_a": ["src/api.rs"],
  "authored_files_b": ["src/consumer.rs"],
  "conflicted": false,
  "conflict_files": [],
  "structural_conflicts": ["contract-break:src/api.rs::compute_score->src/consumer.rs"],
  "verify_passed": false,
  "created_at": 1734400400
}
```

---

## 5. Concurrency & CAS Ref-Transaction Semantics

AgentGithub achieves lock-free optimistic concurrency across multiple local agents and worktrees using Git's native Compare-And-Swap (CAS) ref updates:

1. **Single-Ref CAS:**
   - Creating a new ref MUST guard against races with the all-zero OID:
     `git update-ref <ref> <new_oid> 0000000000000000000000000000000000000000`
   - Updating an existing ref MUST supply the observed `<old_oid>`:
     `git update-ref <ref> <new_oid> <old_oid>`
   - On CAS failure (non-zero exit), the writer MUST reload the ref tip, recompute conflict/admission checks, and retry with bounded backoff or abort.
2. **Multi-Ref Atomic Transactions:**
   - Operations spanning multiple refs (e.g., allocating a number in `refs/agh/meta/counters` and creating `refs/agh/prs/<n>`) MUST use `git update-ref --stdin` with `start`, `update <ref> <new> <old>`, `prepare`, and `commit` so either all refs advance together or none do.
3. **Monotonic Fencing Tokens:**
   - Every `ChangeIntent` admission or scope promotion allocates a strictly increasing `fencing_token: u64`.
   - Any downstream write carrying `actual < expected` MUST be rejected with a stale-fencing-token error (`StaleFencingToken`), preventing delayed/zombie agents from corrupting newer state.
4. **Headless Speculative Replay:**
   - Pairwise PR conflict checks MUST use `git merge-tree --write-tree --merge-base=<base> <head_a> <head_b>` (or `git merge-tree --write-tree <head_a> <head_b>`), which computes the 3-way merge tree strictly in Git's object database without touching the working tree or index.

---

## 6. Security & Role Boundary (`Admin` vs `Agent`)

To prevent autonomous agents from weakening or bypassing their own acceptance tests ("reward hacking"), `AGH-SPEC v0.1` enforces a strict role separation across namespaces:

| Namespace / Operation | `Admin` (Human / Trusted CI) | `Agent` (Autonomous Worker) | Enforcement Mechanism |
| :--- | :--- | :--- | :--- |
| `refs/agh/verify/*` (read) | Read | Read-only (or opaque execution) | Clean-room harness clones/checks out into an isolated temp dir. |
| `refs/agh/verify/*` (write / delete) | **Allow** | **DENY (Fail-Closed)** | Ref update policy + `Agh-Actor` / signed-commit verification rejects agent writes to `refs/agh/verify/*`. |
| `refs/agh/issues/*`, `refs/agh/prs/*` | Read / Write | Read / Write (append-only) | CAS ref updates; history is immutable. |
| `refs/agh/intents/*` | Read / Write / Override | Admit / Promote / Release own intents | Fencing token + fail-closed scope guard blocks undeclared file mutations. |
| `refs/agh/context/*`, `refs/agh/lineage/*` | Read / Write | Read / Write | Append-only audit trail. |
| `.git/agh/hooks.toml` | Read / Write | **Read-only** | Agents MUST NOT edit local hook definitions or reset `max_rounds` without human escalation. |

### 6.1 Circuit Breaker Escalation

Local event hooks MUST enforce a `max_rounds` ceiling (default `3`) per `(event, entity_id)` in `.git/agh/hook_rounds.json`. When `round > max_rounds`, the engine MUST refuse to spawn further agent loops and return `EscalatedToHuman`.

---

## 7. MCP Compact Schema Budget & GitHub Promotion Mapping

### 7.1 8-Primitive Compact MCP Schema (`<= 1,500` Tokens)

Conventional GitHub MCP servers expose 50–100+ fine-grained tools whose JSON schemas consume ~42,000 tokens before the first user prompt. `AGH-SPEC v0.1` constrains the MCP surface to **8 phase-scoped primitives** whose combined tool definitions MUST fit within **`<= 1,500` tokens** (>95% schema reduction):

1. `agh_issue` — Create, list, view, comment, or close local issues (`refs/agh/issues/*`).
2. `agh_pr` — Open, list, view, review, or merge local PRs (`refs/agh/prs/*`).
3. `agh_intent` — Admit, promote, inspect, or release `ChangeIntent` leases (`refs/agh/intents/*`).
4. `agh_verify` — Execute clean-room `refs/agh/verify/*` suites and return compact pass/fail digests.
5. `agh_replay` — Run headless `git merge-tree --write-tree` conflict and lineage analysis.
6. `agh_context` — Save, inspect, or rewind 3-tier GCC reasoning checkpoints (`refs/agh/context/*`).
7. `agh_hooks` — Inspect or dispatch local `.git/agh/hooks.toml` events under `max_rounds` protection.
8. `agh_promote` — Promote verified local Issues/PRs to upstream GitHub (`gh` / REST API).

### 7.2 GitHub Promotion Mapping

When promoting local state to GitHub (`agh promote` / `agh sync`):

| Local `refs/agh/*` Entity | Upstream GitHub Target | Mapping Rule |
| :--- | :--- | :--- |
| `Issue.number` | GitHub Issue `#N` | Persisted back into `Issue.upstream_number = Some(N)`. |
| `PullRequest.head_branch` -> `base_branch` | GitHub Pull Request | Branch pushed to `origin`, PR opened with `Closes #<upstream_number>` when `linked_issue` has an `upstream_number`. |
| `PrReview` & `Comment` | GitHub PR Review / Issue Comment | Exported as a compact summary or mirrored comments; local `refs/agh/*` remains the full audit ledger. |
| `refs/agh/verify/*` & `refs/agh/lineage/*` | PR Check Summary | Summarized in PR body / status check; raw `refs/agh/*` refs are NOT pushed unless explicitly requested (`git push origin 'refs/agh/*:refs/agh/*'`). |
