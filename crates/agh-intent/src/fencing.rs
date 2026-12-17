//! Monotonic fencing tokens & fail-closed scope violation guard — implemented in Phase 3-2 (#15).

use agh_core::error::{AghError, Result};
use agh_core::git_exec::GitRepo;
use agh_core::lock::{FileLock, SharedFileLock};
use agh_core::types::{AccessMode, ChangeIntent, LineRange, ResourceRef, ScopeOperation};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Persisted state stored in `.git/agh/fencing.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FencingState {
    /// Strictly increasing global high-water mark for issued tokens.
    #[serde(default)]
    last_issued: u64,
    /// Latest issued fencing token per intent ID or resource key.
    #[serde(default)]
    tokens: BTreeMap<String, u64>,
}

/// File-backed monotonic fencing token authority guarded by [`FileLock`].
///
/// Tracks strictly increasing fencing tokens per intent or resource in
/// `.git/agh/fencing.json` so stale workers holding expired or superseded
/// tokens are rejected deterministically.
#[derive(Debug, Clone)]
pub struct FencingAuthority {
    state_path: PathBuf,
}

impl FencingAuthority {
    /// Create a `FencingAuthority` backed by `<repo.agh_dir()>/fencing.json`.
    pub fn from_repo(repo: &GitRepo) -> Self {
        Self::new(repo.agh_dir())
    }

    /// Create a `FencingAuthority` storing `fencing.json` inside `agh_dir`.
    pub fn new(agh_dir: impl AsRef<Path>) -> Self {
        Self {
            state_path: agh_dir.as_ref().join("fencing.json"),
        }
    }

    /// Path to the backing `fencing.json` file.
    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    /// Issue a new strictly increasing fencing token for `key` (intent ID or resource key).
    pub fn issue_token(&self, key: &str) -> Result<u64> {
        let key = key.trim();
        if key.is_empty() {
            return Err(AghError::InvalidArgument(
                "fencing key must not be empty".to_string(),
            ));
        }

        if let Some(parent) = self.state_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut guard = FileLock::lock_exclusive(&self.state_path)?;

        let mut state = read_state_from_file(&mut guard)?;
        let prev_for_key = state.tokens.get(key).copied().unwrap_or(0);
        let next = state
            .last_issued
            .max(prev_for_key)
            .checked_add(1)
            .ok_or_else(|| AghError::Storage("fencing token counter overflow".to_string()))?;

        state.last_issued = next;
        state.tokens.insert(key.to_string(), next);

        write_state_to_file(&mut guard, &state)?;
        Ok(next)
    }

    /// Return the latest issued fencing token for `key`, if any.
    pub fn current_token(&self, key: &str) -> Result<Option<u64>> {
        if !self.state_path.exists() {
            return Ok(None);
        }

        let guard = SharedFileLock::lock_shared(&self.state_path)?;

        let state = read_state_from_shared(&guard)?;
        Ok(state.tokens.get(key.trim()).copied())
    }

    /// Verify that `presented_token` is not stale relative to the latest token for `key`.
    ///
    /// Rejects `presented_token == 0` or any token strictly less than the recorded
    /// high-water mark with [`AghError::StaleFencingToken`].
    pub fn verify_token(&self, key: &str, presented_token: u64) -> Result<u64> {
        let expected = self.current_token(key)?.unwrap_or(1).max(1);
        if presented_token < expected {
            return Err(AghError::StaleFencingToken {
                expected,
                actual: presented_token,
            });
        }
        Ok(presented_token)
    }

    /// Verify `presented_token` against both `intent.fencing_token` and any
    /// high-water marks recorded in `fencing.json` for `intent.id` or its
    /// committed resource paths.
    pub fn verify_intent_token(&self, intent: &ChangeIntent, presented_token: u64) -> Result<u64> {
        let mut expected = intent.fencing_token.max(1);

        if self.state_path.exists() {
            let guard = SharedFileLock::lock_shared(&self.state_path)?;
            let state = read_state_from_shared(&guard)?;

            if let Some(&intent_token) = state.tokens.get(intent.id.as_str()) {
                expected = expected.max(intent_token);
            }
            for op in &intent.committed_ops {
                if let Some(path) = resource_path(&op.resource) {
                    let norm = normalize_path(path);
                    if let Some(&res_token) = state.tokens.get(norm.as_str()) {
                        expected = expected.max(res_token);
                    }
                }
            }
        }

        if presented_token < expected {
            return Err(AghError::StaleFencingToken {
                expected,
                actual: presented_token,
            });
        }
        Ok(presented_token)
    }

    /// Return a snapshot of all tracked fencing tokens.
    pub fn snapshot(&self) -> Result<BTreeMap<String, u64>> {
        if !self.state_path.exists() {
            return Ok(BTreeMap::new());
        }

        let guard = SharedFileLock::lock_shared(&self.state_path)?;
        let state = read_state_from_shared(&guard)?;
        Ok(state.tokens)
    }
}

fn read_state_from_file(file: &mut std::fs::File) -> Result<FencingState> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    parse_state_str(&buf)
}

fn read_state_from_shared(mut file: &std::fs::File) -> Result<FencingState> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    parse_state_str(&buf)
}

fn parse_state_str(raw: &str) -> Result<FencingState> {
    if raw.trim().is_empty() {
        return Ok(FencingState::default());
    }
    Ok(serde_json::from_str(raw)?)
}

fn write_state_to_file(file: &mut std::fs::File, state: &FencingState) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(state)?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(&encoded)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

/// Kind of mutation represented by a unified diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationKind {
    Modify,
    Add,
    Delete,
}

/// A single unified diff hunk anchored to base-image coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    /// Target file path normalized without `a/` or `b/` prefixes.
    pub path: String,
    /// Original path when the file was renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Starting line in the base image (1-indexed; 0 for newly created files).
    pub old_start: u32,
    /// Ending line in the base image (1-indexed inclusive; 0 for newly created files).
    pub old_end: u32,
    /// Raw `old_count` parsed from the `@@` hunk header.
    pub old_count: u32,
    /// Starting line in the post-image (1-indexed; 0 for deleted files).
    pub new_start: u32,
    /// Raw `new_count` parsed from the `@@` hunk header.
    pub new_count: u32,
    /// Classification of the mutation (`Modify`, `Add`, or `Delete`).
    pub kind: MutationKind,
    /// Whether the file header declared a rename.
    #[serde(default)]
    pub is_rename: bool,
}

#[derive(Debug, Default)]
struct FileDiffContext {
    old_path: Option<String>,
    new_path: Option<String>,
    is_new_file: bool,
    is_deleted_file: bool,
    is_rename: bool,
    is_binary: bool,
    emitted_hunks: usize,
}

impl FileDiffContext {
    fn effective_path(&self) -> Option<String> {
        if self.is_deleted_file {
            self.old_path.clone().or_else(|| self.new_path.clone())
        } else {
            self.new_path.clone().or_else(|| self.old_path.clone())
        }
    }

    fn flush_if_hunkless(&self, out: &mut Vec<DiffHunk>) {
        if self.emitted_hunks > 0 {
            return;
        }
        if !(self.is_new_file || self.is_deleted_file || self.is_rename || self.is_binary) {
            return;
        }
        let Some(path) = self.effective_path() else {
            return;
        };

        let (kind, old_start, old_end) = if self.is_new_file {
            (MutationKind::Add, 0, 0)
        } else if self.is_deleted_file {
            (MutationKind::Delete, 1, 1)
        } else {
            (MutationKind::Modify, 1, 1)
        };

        out.push(DiffHunk {
            path,
            old_path: if self.is_rename {
                self.old_path.clone()
            } else {
                None
            },
            old_start,
            old_end,
            old_count: u32::from(old_start > 0),
            new_start: if self.is_deleted_file { 0 } else { 1 },
            new_count: u32::from(!self.is_deleted_file),
            kind,
            is_rename: self.is_rename,
        });
    }
}

/// Parse a unified diff into a list of [`DiffHunk`] records with normalized paths,
/// base-image line ranges (`old_start..=old_end`), and mutation kinds.
pub fn parse_unified_diff_hunks(diff: &str) -> Vec<DiffHunk> {
    let lines: Vec<&str> = diff.lines().collect();
    let mut hunks = Vec::new();
    let mut ctx = FileDiffContext::default();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];

        if let Some(rest) = line.strip_prefix("diff --git ") {
            ctx.flush_if_hunkless(&mut hunks);
            ctx = FileDiffContext::default();
            if let Some((a, b)) = parse_diff_git_paths(rest) {
                ctx.old_path = Some(a);
                ctx.new_path = Some(b);
            }
            i += 1;
            continue;
        }

        if line.starts_with("new file mode ") {
            ctx.is_new_file = true;
            i += 1;
            continue;
        }

        if line.starts_with("deleted file mode ") {
            ctx.is_deleted_file = true;
            i += 1;
            continue;
        }

        if let Some(from) = line.strip_prefix("rename from ") {
            ctx.is_rename = true;
            ctx.old_path = Some(normalize_path(from.trim()));
            i += 1;
            continue;
        }

        if let Some(to) = line.strip_prefix("rename to ") {
            ctx.is_rename = true;
            ctx.new_path = Some(normalize_path(to.trim()));
            i += 1;
            continue;
        }

        if line.starts_with("Binary files ") && line.ends_with(" differ") {
            ctx.is_binary = true;
            i += 1;
            continue;
        }

        if let Some(raw_old) = line.strip_prefix("--- ") {
            let trimmed = strip_diff_timestamp(raw_old);
            if trimmed == "/dev/null" {
                ctx.is_new_file = true;
            } else {
                // Support plain `diff -u` without a preceding `diff --git` line.
                if ctx.emitted_hunks > 0 {
                    ctx.flush_if_hunkless(&mut hunks);
                    ctx = FileDiffContext::default();
                }
                ctx.old_path = Some(normalize_diff_path(trimmed));
            }
            i += 1;
            continue;
        }

        if let Some(raw_new) = line.strip_prefix("+++ ") {
            let trimmed = strip_diff_timestamp(raw_new);
            if trimmed == "/dev/null" {
                ctx.is_deleted_file = true;
            } else {
                ctx.new_path = Some(normalize_diff_path(trimmed));
            }
            i += 1;
            continue;
        }

        if let Some((hdr_old_start, hdr_old_count, hdr_new_start, hdr_new_count)) =
            parse_hunk_header(line)
        {
            i += 1;
            let mut old_cursor = hdr_old_start;
            let mut min_touched: Option<u32> = None;
            let mut max_touched: Option<u32> = None;
            let mut saw_body = false;
            let mut saw_minus = false;
            let mut saw_plus = false;
            let mut prev_was_minus = false;

            while i < lines.len() {
                let body_line = lines[i];
                if is_diff_control_line(body_line) {
                    break;
                }

                if let Some(first) = body_line.as_bytes().first().copied() {
                    match first {
                        b' ' => {
                            saw_body = true;
                            old_cursor = old_cursor.saturating_add(1);
                            prev_was_minus = false;
                        }
                        b'-' => {
                            saw_body = true;
                            saw_minus = true;
                            prev_was_minus = true;
                            record_touched(&mut min_touched, &mut max_touched, old_cursor);
                            old_cursor = old_cursor.saturating_add(1);
                        }
                        b'+' => {
                            saw_body = true;
                            saw_plus = true;
                            if !prev_was_minus {
                                if hdr_old_start == 0 && hdr_old_count == 0 {
                                    record_touched(&mut min_touched, &mut max_touched, 0);
                                } else if hdr_old_count == 0 {
                                    record_touched(
                                        &mut min_touched,
                                        &mut max_touched,
                                        hdr_old_start,
                                    );
                                } else if old_cursor <= 1 {
                                    record_touched(&mut min_touched, &mut max_touched, 1);
                                } else {
                                    // Pure insertion between `old_cursor - 1` and `old_cursor`.
                                    record_touched(
                                        &mut min_touched,
                                        &mut max_touched,
                                        old_cursor.saturating_sub(1),
                                    );
                                    record_touched(&mut min_touched, &mut max_touched, old_cursor);
                                }
                            }
                        }
                        b'\\' => {
                            // `\ No newline at end of file` — does not advance line counters.
                        }
                        _ => break,
                    }
                } else {
                    break;
                }
                i += 1;
            }

            let (old_start, old_end) = match (min_touched, max_touched) {
                (Some(lo), Some(hi)) => (lo, hi),
                _ => {
                    let end = if hdr_old_count == 0 {
                        hdr_old_start
                    } else {
                        hdr_old_start.saturating_add(hdr_old_count.saturating_sub(1))
                    };
                    (hdr_old_start, end)
                }
            };

            let kind = if ctx.is_new_file {
                MutationKind::Add
            } else if ctx.is_deleted_file {
                MutationKind::Delete
            } else if saw_body {
                match (saw_plus, saw_minus) {
                    (true, false) => MutationKind::Add,
                    (false, true) => MutationKind::Delete,
                    _ => MutationKind::Modify,
                }
            } else if hdr_old_count == 0 && hdr_new_count > 0 {
                MutationKind::Add
            } else if hdr_new_count == 0 && hdr_old_count > 0 {
                MutationKind::Delete
            } else {
                MutationKind::Modify
            };

            if let Some(path) = ctx.effective_path() {
                hunks.push(DiffHunk {
                    path,
                    old_path: if ctx.is_rename {
                        ctx.old_path.clone()
                    } else {
                        None
                    },
                    old_start,
                    old_end,
                    old_count: hdr_old_count,
                    new_start: hdr_new_start,
                    new_count: hdr_new_count,
                    kind,
                    is_rename: ctx.is_rename,
                });
                ctx.emitted_hunks += 1;
            }
            continue;
        }

        i += 1;
    }

    ctx.flush_if_hunkless(&mut hunks);
    hunks
}

fn record_touched(min_v: &mut Option<u32>, max_v: &mut Option<u32>, line: u32) {
    *min_v = Some(min_v.map_or(line, |cur| cur.min(line)));
    *max_v = Some(max_v.map_or(line, |cur| cur.max(line)));
}

fn is_diff_control_line(line: &str) -> bool {
    line.starts_with("diff --git ")
        || line.starts_with("@@ ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("index ")
        || line.starts_with("Binary files ")
}

fn parse_diff_git_paths(rest: &str) -> Option<(String, String)> {
    let mut parts = rest.split_whitespace();
    let a = parts.next()?;
    let b = parts.next()?;
    Some((normalize_diff_path(a), normalize_diff_path(b)))
}

fn strip_diff_timestamp(raw: &str) -> &str {
    raw.split('\t').next().unwrap_or(raw).trim()
}

fn normalize_diff_path(raw: &str) -> String {
    let unquoted = raw.trim().trim_matches('"');
    let stripped = unquoted
        .strip_prefix("a/")
        .or_else(|| unquoted.strip_prefix("b/"))
        .unwrap_or(unquoted);
    normalize_path(stripped)
}

fn normalize_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let is_abs = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for comp in replaced.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                if let Some(&last) = parts.last()
                    && last != ".."
                {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let range_spec = &rest[..end_idx];
    let mut tokens = range_spec.split_whitespace();
    let old_part = tokens.next()?.strip_prefix('-')?;
    let new_part = tokens.next()?.strip_prefix('+')?;
    let (old_start, old_count) = parse_range_pair(old_part)?;
    let (new_start, new_count) = parse_range_pair(new_part)?;
    Some((old_start, old_count, new_start, new_count))
}

fn parse_range_pair(spec: &str) -> Option<(u32, u32)> {
    if let Some((start_s, count_s)) = spec.split_once(',') {
        Some((start_s.parse().ok()?, count_s.parse().ok()?))
    } else {
        Some((spec.parse().ok()?, 1))
    }
}

/// Conservatively map a [`DiffHunk`] to a 1-indexed inclusive [`LineRange`] in the
/// base-image coordinate system.
///
/// Pure insertions at line `0` (top of a new or empty file) map conservatively to
/// `1..=1`; all other hunks map to `old_start.max(1)..=old_end.max(old_start.max(1))`.
pub fn map_hunk_to_base_range(hunk: &DiffHunk) -> LineRange {
    let start = hunk.old_start.max(1);
    let end = hunk.old_end.max(start);
    LineRange { start, end }
}

/// Verified mutation summary returned when [`ScopeGuard::verify_mutation`] succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardReport {
    pub intent_id: String,
    pub verified_token: u64,
    pub checked_at: u64,
    pub hunks_checked: usize,
    pub touched_files: Vec<String>,
    pub hunks: Vec<DiffHunk>,
}

/// Fail-closed scope guard enforcing lease validity, monotonic fencing tokens,
/// and base-image coordinate containment against a [`ChangeIntent`].
pub struct ScopeGuard;

impl ScopeGuard {
    /// Verify a candidate `unified_diff` against `intent`, `presented_token`, and `now`.
    ///
    /// Fail-closed checks:
    /// 1. Rejects stale fencing tokens (`presented_token < intent.fencing_token.max(1)`)
    ///    with [`AghError::StaleFencingToken`].
    /// 2. Rejects stale intents and expired leases (`now >= intent.lease_expires_at`)
    ///    with [`AghError::ScopeViolation`].
    /// 3. Parses all unified diff hunks, maps each to base-image coordinates via
    ///    [`map_hunk_to_base_range`], and rejects with [`AghError::ScopeViolation`]
    ///    if ANY hunk touches a file or line range not contained in `intent.committed_ops`
    ///    with a compatible mutating [`AccessMode`] (`Write`, `Extend`, `Delete`, `Rename`).
    /// 4. When a rejected hunk matches `intent.contingent_ops`, includes an explicit
    ///    promotion hint in the returned error message.
    pub fn verify_mutation(
        intent: &ChangeIntent,
        presented_token: u64,
        now: u64,
        unified_diff: &str,
    ) -> Result<GuardReport> {
        let expected_token = intent.fencing_token.max(1);
        if presented_token < expected_token {
            return Err(AghError::StaleFencingToken {
                expected: expected_token,
                actual: presented_token,
            });
        }

        if intent.stale {
            return Err(AghError::ScopeViolation(format!(
                "intent '{}' is marked stale and cannot commit mutations",
                intent.id
            )));
        }

        if now >= intent.lease_expires_at {
            return Err(AghError::ScopeViolation(format!(
                "lease expired for intent '{}' (expired_at={}, now={})",
                intent.id, intent.lease_expires_at, now
            )));
        }

        let hunks = parse_unified_diff_hunks(unified_diff);
        let mut violations = Vec::new();
        let mut touched_set = BTreeSet::new();

        for hunk in &hunks {
            let base_range = map_hunk_to_base_range(hunk);
            touched_set.insert(hunk.path.clone());

            let allowed = intent
                .committed_ops
                .iter()
                .any(|op| op_authorizes_hunk(op, hunk, base_range));

            if !allowed {
                let matches_contingent = intent
                    .contingent_ops
                    .iter()
                    .any(|op| op_authorizes_hunk(op, hunk, base_range));

                let mut msg = format!(
                    "{} ({:?}, base lines {}..={}) is outside committed_ops of intent '{}'",
                    hunk.path, hunk.kind, base_range.start, base_range.end, intent.id
                );
                if matches_contingent {
                    msg.push_str(&format!(
                        "; promotion hint: '{}' is declared in contingent_ops — promote it to committed_ops (e.g. `agh promote --intent {} --path {}`) and retry with the new fencing token",
                        hunk.path, intent.id, hunk.path
                    ));
                }
                violations.push(msg);
            }
        }

        if !violations.is_empty() {
            return Err(AghError::ScopeViolation(violations.join(" | ")));
        }

        Ok(GuardReport {
            intent_id: intent.id.clone(),
            verified_token: presented_token,
            checked_at: now,
            hunks_checked: hunks.len(),
            touched_files: touched_set.into_iter().collect(),
            hunks,
        })
    }

    /// Verify a candidate mutation against both the persisted [`FencingAuthority`]
    /// high-water marks and [`ScopeGuard::verify_mutation`].
    pub fn verify_mutation_with_authority(
        authority: &FencingAuthority,
        intent: &ChangeIntent,
        presented_token: u64,
        now: u64,
        unified_diff: &str,
    ) -> Result<GuardReport> {
        authority.verify_intent_token(intent, presented_token)?;
        Self::verify_mutation(intent, presented_token, now, unified_diff)
    }
}

fn op_authorizes_hunk(op: &ScopeOperation, hunk: &DiffHunk, base_range: LineRange) -> bool {
    if !mode_allows_mutation(op.mode, hunk) {
        return false;
    }
    resource_contains_hunk(&op.resource, hunk, base_range)
}

fn mode_allows_mutation(mode: AccessMode, hunk: &DiffHunk) -> bool {
    match mode {
        AccessMode::Read => false,
        AccessMode::Write => true,
        AccessMode::Extend => matches!(hunk.kind, MutationKind::Add | MutationKind::Modify),
        AccessMode::Delete => hunk.kind == MutationKind::Delete,
        AccessMode::Rename => hunk.is_rename,
    }
}

fn resource_contains_hunk(resource: &ResourceRef, hunk: &DiffHunk, base_range: LineRange) -> bool {
    match resource {
        ResourceRef::File { path } => path_matches_hunk(path, hunk),
        ResourceRef::Region { path, range } => {
            path_matches_hunk(path, hunk)
                && range.start <= base_range.start
                && base_range.end <= range.end
        }
        // Fail-closed: symbol and contract refs do not grant unmapped line-level edits.
        ResourceRef::Symbol { .. } | ResourceRef::Contract { .. } => false,
    }
}

fn path_matches_hunk(declared_path: &str, hunk: &DiffHunk) -> bool {
    let norm = normalize_path(declared_path);
    if norm == hunk.path {
        return true;
    }
    if hunk.is_rename
        && let Some(old_path) = &hunk.old_path
        && norm == *old_path
    {
        return true;
    }
    false
}

fn resource_path(resource: &ResourceRef) -> Option<&str> {
    match resource {
        ResourceRef::File { path }
        | ResourceRef::Region { path, .. }
        | ResourceRef::Symbol { path, .. } => Some(path.as_str()),
        ResourceRef::Contract { .. } => None,
    }
}
