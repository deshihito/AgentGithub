//! Derived `redb` index cache and deterministic rebuild engine (Phase 1-3, #7).
//!
//! Stores per-ref OID watermarks and materialized `Issue` / `PullRequest` views
//! in `.git/agh/cache.redb` so high-frequency read queries avoid walking Git
//! commit histories while remaining 100% reconstructible from `refs/agh/*`.

use crate::error::{AghError, Result};
use crate::git_exec::GitRepo;
use crate::types::{Issue, IssueState, PrState, PullRequest};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};

/// Git ref prefix for materialized local Issues.
pub const ISSUES_REF_PREFIX: &str = "refs/agh/issues/";

/// Git ref prefix for materialized local Pull Requests.
pub const PRS_REF_PREFIX: &str = "refs/agh/prs/";

/// Default cache filename inside `.git/agh/`.
pub const CACHE_FILENAME: &str = "cache.redb";

/// Ref OID watermarks: `ref_name -> tip_oid`.
const REF_WATERMARKS: TableDefinition<&str, &str> = TableDefinition::new("ref_watermarks");

/// Materialized Issues keyed by issue number: `u64 -> canonical JSON`.
const ISSUES: TableDefinition<u64, &str> = TableDefinition::new("issues");

/// Materialized Pull Requests keyed by PR number: `u64 -> canonical JSON`.
const PRS: TableDefinition<u64, &str> = TableDefinition::new("prs");

/// Summary of work performed during an incremental sync or full rebuild.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncStats {
    /// Number of issue refs loaded from Git and written to `redb`.
    pub issues_updated: usize,
    /// Number of PR refs loaded from Git and written to `redb`.
    pub prs_updated: usize,
    /// Number of refs skipped because their tip OID matched the cached watermark.
    pub refs_skipped: usize,
    /// Number of stale refs pruned because they no longer exist under `refs/agh/*`.
    pub refs_pruned: usize,
}

impl SyncStats {
    /// Total number of refs reloaded from Git object storage.
    pub fn total_reloaded(&self) -> usize {
        self.issues_updated + self.prs_updated
    }
}

/// Local `redb`-backed derived index cache for `refs/agh/issues/*` and `refs/agh/prs/*`.
pub struct DerivedIndex {
    db: Database,
    path: PathBuf,
}

impl std::fmt::Debug for DerivedIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DerivedIndex")
            .field("path", &self.path)
            .finish()
    }
}

impl DerivedIndex {
    /// Open (or create) the derived index at `<git-common-dir>/agh/cache.redb`.
    ///
    /// Automatically creates the `.git/agh` directory if it does not yet exist.
    pub fn open(repo: &GitRepo) -> Result<Self> {
        let agh_dir = repo.agh_dir();
        std::fs::create_dir_all(&agh_dir)?;
        Self::open_at(agh_dir.join(CACHE_FILENAME))
    }

    /// Open (or create) the derived index at an explicit path.
    pub fn open_at(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Database::create(&path).map_err(storage_err)?;
        let index = Self { db, path };
        index.ensure_tables()?;
        Ok(index)
    }

    /// Path to the underlying `redb` cache file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Incrementally synchronize the cache against `refs/agh/issues/*` and `refs/agh/prs/*`.
    ///
    /// - Refs whose tip OID matches `REF_WATERMARKS` are skipped without reading Git blobs.
    /// - New or modified refs are loaded from commit blobs (`state.json` or `event.json`).
    /// - Deleted refs are pruned from both `REF_WATERMARKS` and the entity tables.
    pub fn sync_incremental(&self, repo: &GitRepo) -> Result<SyncStats> {
        let cached_watermarks = self.all_watermarks()?;
        let issue_refs = repo.list_refs(ISSUES_REF_PREFIX)?;
        let pr_refs = repo.list_refs(PRS_REF_PREFIX)?;

        let mut stats = SyncStats::default();
        let mut live_refs = BTreeSet::new();
        let mut issue_updates: Vec<(String, String, u64, String)> = Vec::new();
        let mut pr_updates: Vec<(String, String, u64, String)> = Vec::new();

        for (ref_name, oid) in issue_refs {
            let Some(number) = parse_ref_number(&ref_name, ISSUES_REF_PREFIX) else {
                continue;
            };
            live_refs.insert(ref_name.clone());

            if cached_watermarks.get(&ref_name).map(String::as_str) == Some(oid.as_str()) {
                stats.refs_skipped += 1;
                continue;
            }

            let issue: Issue = read_commit_payload(repo, &oid)?;
            let json = serde_json::to_string(&issue)?;
            issue_updates.push((ref_name, oid, number, json));
            stats.issues_updated += 1;
        }

        for (ref_name, oid) in pr_refs {
            let Some(number) = parse_ref_number(&ref_name, PRS_REF_PREFIX) else {
                continue;
            };
            live_refs.insert(ref_name.clone());

            if cached_watermarks.get(&ref_name).map(String::as_str) == Some(oid.as_str()) {
                stats.refs_skipped += 1;
                continue;
            }

            let pr: PullRequest = read_commit_payload(repo, &oid)?;
            let json = serde_json::to_string(&pr)?;
            pr_updates.push((ref_name, oid, number, json));
            stats.prs_updated += 1;
        }

        let pruned_refs: Vec<String> = cached_watermarks
            .keys()
            .filter(|r| !live_refs.contains(*r))
            .cloned()
            .collect();
        stats.refs_pruned = pruned_refs.len();

        if issue_updates.is_empty() && pr_updates.is_empty() && pruned_refs.is_empty() {
            return Ok(stats);
        }

        let write_txn = self.db.begin_write().map_err(storage_err)?;
        {
            let mut wm_table = write_txn.open_table(REF_WATERMARKS).map_err(storage_err)?;
            let mut issues_table = write_txn.open_table(ISSUES).map_err(storage_err)?;
            let mut prs_table = write_txn.open_table(PRS).map_err(storage_err)?;

            for (ref_name, oid, number, json) in &issue_updates {
                issues_table
                    .insert(*number, json.as_str())
                    .map_err(storage_err)?;
                wm_table
                    .insert(ref_name.as_str(), oid.as_str())
                    .map_err(storage_err)?;
            }

            for (ref_name, oid, number, json) in &pr_updates {
                prs_table
                    .insert(*number, json.as_str())
                    .map_err(storage_err)?;
                wm_table
                    .insert(ref_name.as_str(), oid.as_str())
                    .map_err(storage_err)?;
            }

            for ref_name in &pruned_refs {
                wm_table.remove(ref_name.as_str()).map_err(storage_err)?;
                if let Some(number) = parse_ref_number(ref_name, ISSUES_REF_PREFIX) {
                    issues_table.remove(number).map_err(storage_err)?;
                } else if let Some(number) = parse_ref_number(ref_name, PRS_REF_PREFIX) {
                    prs_table.remove(number).map_err(storage_err)?;
                }
            }
        }
        write_txn.commit().map_err(storage_err)?;

        Ok(stats)
    }

    /// Wipe all cached tables and deterministically rebuild the index from `refs/agh/*`.
    ///
    /// Corresponds to `agh doctor --rebuild-index`.
    pub fn rebuild(&self, repo: &GitRepo) -> Result<SyncStats> {
        let mut issue_refs = repo.list_refs(ISSUES_REF_PREFIX)?;
        issue_refs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut pr_refs = repo.list_refs(PRS_REF_PREFIX)?;
        pr_refs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut stats = SyncStats::default();
        let mut issues_to_write: Vec<(String, String, u64, String)> = Vec::new();
        let mut prs_to_write: Vec<(String, String, u64, String)> = Vec::new();

        for (ref_name, oid) in issue_refs {
            let Some(number) = parse_ref_number(&ref_name, ISSUES_REF_PREFIX) else {
                continue;
            };
            let issue: Issue = read_commit_payload(repo, &oid)?;
            let json = serde_json::to_string(&issue)?;
            issues_to_write.push((ref_name, oid, number, json));
            stats.issues_updated += 1;
        }

        for (ref_name, oid) in pr_refs {
            let Some(number) = parse_ref_number(&ref_name, PRS_REF_PREFIX) else {
                continue;
            };
            let pr: PullRequest = read_commit_payload(repo, &oid)?;
            let json = serde_json::to_string(&pr)?;
            prs_to_write.push((ref_name, oid, number, json));
            stats.prs_updated += 1;
        }

        let write_txn = self.db.begin_write().map_err(storage_err)?;
        let _ = write_txn.delete_table(REF_WATERMARKS);
        let _ = write_txn.delete_table(ISSUES);
        let _ = write_txn.delete_table(PRS);
        {
            let mut wm_table = write_txn.open_table(REF_WATERMARKS).map_err(storage_err)?;
            let mut issues_table = write_txn.open_table(ISSUES).map_err(storage_err)?;
            let mut prs_table = write_txn.open_table(PRS).map_err(storage_err)?;

            for (ref_name, oid, number, json) in &issues_to_write {
                issues_table
                    .insert(*number, json.as_str())
                    .map_err(storage_err)?;
                wm_table
                    .insert(ref_name.as_str(), oid.as_str())
                    .map_err(storage_err)?;
            }

            for (ref_name, oid, number, json) in &prs_to_write {
                prs_table
                    .insert(*number, json.as_str())
                    .map_err(storage_err)?;
                wm_table
                    .insert(ref_name.as_str(), oid.as_str())
                    .map_err(storage_err)?;
            }
        }
        write_txn.commit().map_err(storage_err)?;

        Ok(stats)
    }

    /// Query materialized Issues with optional `state`, `label`, and `assignee` filters.
    ///
    /// Results are returned in deterministic ascending `number` order.
    pub fn query_issues(
        &self,
        state: Option<IssueState>,
        label: Option<&str>,
        assignee: Option<&str>,
    ) -> Result<Vec<Issue>> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let table = read_txn.open_table(ISSUES).map_err(storage_err)?;
        let mut results = Vec::new();

        for entry in table.iter().map_err(storage_err)? {
            let (_key, val) = entry.map_err(storage_err)?;
            let issue: Issue = serde_json::from_str(val.value())?;

            if let Some(expected_state) = state
                && issue.state != expected_state
            {
                continue;
            }
            if let Some(expected_label) = label
                && !issue.labels.iter().any(|l| l == expected_label)
            {
                continue;
            }
            if let Some(expected_assignee) = assignee
                && !issue.assignees.iter().any(|a| a == expected_assignee)
            {
                continue;
            }
            results.push(issue);
        }

        Ok(results)
    }

    /// Query materialized Pull Requests with optional `state`, `base_branch`, and `head_branch` filters.
    ///
    /// Results are returned in deterministic ascending `number` order.
    pub fn query_prs(
        &self,
        state: Option<PrState>,
        base_branch: Option<&str>,
        head_branch: Option<&str>,
    ) -> Result<Vec<PullRequest>> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let table = read_txn.open_table(PRS).map_err(storage_err)?;
        let mut results = Vec::new();

        for entry in table.iter().map_err(storage_err)? {
            let (_key, val) = entry.map_err(storage_err)?;
            let pr: PullRequest = serde_json::from_str(val.value())?;

            if let Some(expected_state) = state
                && pr.state != expected_state
            {
                continue;
            }
            if let Some(expected_base) = base_branch
                && pr.base_branch != expected_base
            {
                continue;
            }
            if let Some(expected_head) = head_branch
                && pr.head_branch != expected_head
            {
                continue;
            }
            results.push(pr);
        }

        Ok(results)
    }

    /// Fetch a single cached Issue by number.
    pub fn get_issue(&self, number: u64) -> Result<Option<Issue>> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let table = read_txn.open_table(ISSUES).map_err(storage_err)?;
        match table.get(number).map_err(storage_err)? {
            Some(guard) => Ok(Some(serde_json::from_str(guard.value())?)),
            None => Ok(None),
        }
    }

    /// Fetch a single cached Pull Request by number.
    pub fn get_pr(&self, number: u64) -> Result<Option<PullRequest>> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let table = read_txn.open_table(PRS).map_err(storage_err)?;
        match table.get(number).map_err(storage_err)? {
            Some(guard) => Ok(Some(serde_json::from_str(guard.value())?)),
            None => Ok(None),
        }
    }

    /// Fetch the cached watermark OID for a specific Git ref.
    pub fn get_watermark(&self, ref_name: &str) -> Result<Option<String>> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let table = read_txn.open_table(REF_WATERMARKS).map_err(storage_err)?;
        Ok(table
            .get(ref_name)
            .map_err(storage_err)?
            .map(|g| g.value().to_string()))
    }

    /// Return all cached ref watermarks in deterministic sorted order.
    pub fn all_watermarks(&self) -> Result<BTreeMap<String, String>> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let table = read_txn.open_table(REF_WATERMARKS).map_err(storage_err)?;
        let mut map = BTreeMap::new();
        for entry in table.iter().map_err(storage_err)? {
            let (k, v) = entry.map_err(storage_err)?;
            map.insert(k.value().to_string(), v.value().to_string());
        }
        Ok(map)
    }

    fn ensure_tables(&self) -> Result<()> {
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        {
            let _ = write_txn.open_table(REF_WATERMARKS).map_err(storage_err)?;
            let _ = write_txn.open_table(ISSUES).map_err(storage_err)?;
            let _ = write_txn.open_table(PRS).map_err(storage_err)?;
        }
        write_txn.commit().map_err(storage_err)?;
        Ok(())
    }
}

fn parse_ref_number(ref_name: &str, prefix: &str) -> Option<u64> {
    let suffix = ref_name.strip_prefix(prefix)?;
    if suffix.contains('/') {
        return None;
    }
    suffix.parse::<u64>().ok()
}

/// Read a materialized entity payload from a commit's `state.json` or `event.json` blob.
fn read_commit_payload<T: DeserializeOwned>(repo: &GitRepo, commit_oid: &str) -> Result<T> {
    let state_spec = format!("{commit_oid}:state.json");
    let event_spec = format!("{commit_oid}:event.json");

    let bytes = match repo.cat_file(&state_spec) {
        Ok(b) => b,
        Err(_) => repo.cat_file(&event_spec)?,
    };

    match serde_json::from_slice::<T>(&bytes) {
        Ok(val) => Ok(val),
        Err(direct_err) => {
            // Also support event envelopes that wrap the materialized entity under
            // `payload` or `state`.
            if let Ok(serde_json::Value::Object(mut obj)) =
                serde_json::from_slice::<serde_json::Value>(&bytes)
            {
                for key in ["payload", "state"] {
                    if let Some(inner) = obj.remove(key)
                        && let Ok(val) = serde_json::from_value::<T>(inner)
                    {
                        return Ok(val);
                    }
                }
            }
            Err(AghError::SerdeJson(direct_err))
        }
    }
}

fn storage_err(err: impl Display) -> AghError {
    AghError::Storage(err.to_string())
}
