//! GCC-style 3-tier reasoning context & atomic `agh rewind` — implemented in Phase 4-1 (#18).

use crate::error::{AghError, Result};
use crate::git_exec::{GitRepo, validate_git_ref_arg};
use crate::types::{ContextCheckpoint, now_unix_secs};
use serde::{Deserialize, Serialize};

const CONTEXT_REF_PREFIX: &str = "refs/agh/context/";

/// Abstraction tier for Git-Context-Controller (arXiv:2508.00031) retrieval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextResolution {
    /// Tier 1: High-level goal and architectural roadmap.
    Roadmap,
    /// Tier 2: Milestone commit summary and key decisions.
    Summary,
    /// Tier 3: Fine-grained Observation-Thought-Action (OTA) execution trace.
    Trace,
}

/// Scoped context payload returned by [`ContextStore::retrieve`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrievedContext {
    pub checkpoint_id: String,
    pub branch: String,
    pub commit_oid: String,
    pub resolution: ContextResolution,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_snapshot: Option<u64>,
    pub created_at: u64,
}

/// Result of an atomic [`ContextStore::rewind`] operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindOutcome {
    pub checkpoint: ContextCheckpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_snapshot: Option<u64>,
    pub context_commit_oid: String,
    pub restored_head_oid: String,
}

/// Git-native store for 3-tier GCC reasoning context chains under `refs/agh/context/<sanitized_branch>`.
#[derive(Debug, Clone)]
pub struct ContextStore {
    repo: GitRepo,
}

impl ContextStore {
    /// Create a new [`ContextStore`] backed by `repo`.
    pub fn new(repo: GitRepo) -> Self {
        Self { repo }
    }

    /// Borrow the underlying [`GitRepo`].
    pub fn repo(&self) -> &GitRepo {
        &self.repo
    }

    /// Compute the Git ref name for a branch's context chain (`refs/agh/context/<sanitized_branch>`).
    pub fn ref_name(branch: &str) -> Result<String> {
        let sanitized = sanitize_branch(branch)?;
        Ok(format!("{CONTEXT_REF_PREFIX}{sanitized}"))
    }

    /// Record a new 3-tier reasoning context checkpoint anchored to the current `HEAD` commit.
    ///
    /// Returns the generated checkpoint ID (`cp-<short>`).
    pub fn checkpoint(
        &self,
        branch: &str,
        roadmap: impl Into<String>,
        commit_summary: impl Into<String>,
        ota_trace: impl Into<String>,
        pr_snapshot: Option<u64>,
    ) -> Result<String> {
        let branch_trimmed = branch.trim();
        validate_git_ref_arg(branch_trimmed)?;
        let ref_name = Self::ref_name(branch_trimmed)?;

        let commit_oid = self
            .repo
            .rev_parse_opt("HEAD")
            .ok_or_else(|| AghError::NotFound {
                kind: "commit".to_string(),
                id: "HEAD".to_string(),
            })?;

        let parent_oid = self.repo.rev_parse_opt(&ref_name);
        let created_at = now_unix_secs();

        let roadmap = roadmap.into();
        let commit_summary = commit_summary.into();
        let ota_trace = ota_trace.into();

        // Compute deterministic short checkpoint ID from the pre-image via Git's hash-object.
        let preimage = serde_json::json!({
            "branch": branch_trimmed,
            "commit_oid": commit_oid,
            "parent_oid": parent_oid,
            "roadmap": roadmap,
            "commit_summary": commit_summary,
            "ota_trace": ota_trace,
            "pr_snapshot": pr_snapshot,
            "created_at": created_at,
        });
        let preimage_hash = self
            .repo
            .run_with_stdin(&["hash-object", "--stdin"], &serde_json::to_vec(&preimage)?)?;
        let short_hash: String = preimage_hash.trim().chars().take(8).collect();
        let checkpoint_id = format!("cp-{short_hash}");

        let checkpoint = ContextCheckpoint {
            id: checkpoint_id.clone(),
            branch: branch_trimmed.to_string(),
            commit_oid: commit_oid.clone(),
            roadmap,
            commit_summary,
            ota_trace,
            pr_snapshot,
            created_at,
        };

        let payload = serde_json::to_vec_pretty(&checkpoint)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self
            .repo
            .write_single_file_tree("checkpoint.json", &blob_oid)?;

        let mut message = format!(
            "context.checkpoint: {checkpoint_id} ({branch_trimmed})\n\nAgh-Entity: context\nAgh-Event: context.checkpoint\nAgh-Checkpoint-Id: {checkpoint_id}\nAgh-Branch: {branch_trimmed}\nAgh-Code-Commit: {commit_oid}\n"
        );
        if let Some(pr) = pr_snapshot {
            message.push_str(&format!("Agh-Pr-Snapshot: {pr}\n"));
        }

        let context_commit_oid =
            self.repo
                .commit_tree(&tree_oid, parent_oid.as_deref(), &message)?;
        self.repo
            .update_ref(&ref_name, &context_commit_oid, parent_oid.as_deref())?;

        Ok(checkpoint_id)
    }

    /// Retrieve only the requested abstraction tier from the latest checkpoint on `branch`.
    pub fn retrieve(
        &self,
        branch: &str,
        resolution: ContextResolution,
    ) -> Result<RetrievedContext> {
        let ref_name = Self::ref_name(branch)?;
        let tip_oid = self
            .repo
            .rev_parse_opt(&ref_name)
            .ok_or_else(|| AghError::NotFound {
                kind: "context".to_string(),
                id: branch.trim().to_string(),
            })?;

        let cp = self.read_checkpoint_at(&tip_oid)?;
        let content = match resolution {
            ContextResolution::Roadmap => cp.roadmap,
            ContextResolution::Summary => cp.commit_summary,
            ContextResolution::Trace => cp.ota_trace,
        };

        Ok(RetrievedContext {
            checkpoint_id: cp.id,
            branch: cp.branch,
            commit_oid: cp.commit_oid,
            resolution,
            content,
            pr_snapshot: cp.pr_snapshot,
            created_at: cp.created_at,
        })
    }

    /// Walk the context ref history for `branch` from newest to oldest.
    pub fn list_checkpoints(&self, branch: &str) -> Result<Vec<ContextCheckpoint>> {
        let ref_name = Self::ref_name(branch)?;
        if self.repo.rev_parse_opt(&ref_name).is_none() {
            return Ok(Vec::new());
        }

        let rev_list = self.repo.run(&["rev-list", &ref_name])?;
        let mut checkpoints = Vec::new();
        for oid in rev_list.lines().map(str::trim).filter(|l| !l.is_empty()) {
            checkpoints.push(self.read_checkpoint_at(oid)?);
        }
        Ok(checkpoints)
    }

    /// Atomically rewind `branch` HEAD (`git reset --hard <commit_oid>`) and the context ref tip
    /// back to `checkpoint_id`, returning the restored checkpoint and its PR snapshot ID.
    pub fn rewind(&self, branch: &str, checkpoint_id: &str) -> Result<RewindOutcome> {
        let branch_trimmed = branch.trim();
        validate_git_ref_arg(branch_trimmed)?;
        let target_id = checkpoint_id.trim();
        if target_id.is_empty() {
            return Err(AghError::InvalidArgument(
                "checkpoint_id cannot be empty".to_string(),
            ));
        }

        let ref_name = Self::ref_name(branch_trimmed)?;
        let current_tip = self
            .repo
            .rev_parse_opt(&ref_name)
            .ok_or_else(|| AghError::NotFound {
                kind: "context".to_string(),
                id: branch_trimmed.to_string(),
            })?;

        let rev_list = self.repo.run(&["rev-list", &ref_name])?;
        let mut matched: Option<(String, ContextCheckpoint)> = None;
        for oid in rev_list.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let cp = self.read_checkpoint_at(oid)?;
            if cp.id == target_id {
                matched = Some((oid.to_string(), cp));
                break;
            }
        }

        let (target_context_oid, checkpoint) = matched.ok_or_else(|| AghError::NotFound {
            kind: "checkpoint".to_string(),
            id: target_id.to_string(),
        })?;

        // Verify the target code commit exists before mutating HEAD or refs.
        let restored_head_oid =
            self.repo
                .rev_parse_opt(&checkpoint.commit_oid)
                .ok_or_else(|| AghError::NotFound {
                    kind: "commit".to_string(),
                    id: checkpoint.commit_oid.clone(),
                })?;

        // Ensure we are on the requested branch before resetting HEAD.
        let current_branch = self
            .repo
            .run(&["symbolic-ref", "--short", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string());
        if current_branch.as_deref() != Some(branch_trimmed) {
            self.repo.run(&["checkout", branch_trimmed])?;
        }

        // Restore working tree and branch HEAD to the checkpoint's recorded commit.
        self.repo.run(&["reset", "--hard", &restored_head_oid])?;

        // CAS-update the context ref tip to the rewound checkpoint commit.
        self.repo
            .update_ref(&ref_name, &target_context_oid, Some(&current_tip))?;

        let pr_snapshot = checkpoint.pr_snapshot;
        Ok(RewindOutcome {
            checkpoint,
            pr_snapshot,
            context_commit_oid: target_context_oid,
            restored_head_oid,
        })
    }

    fn read_checkpoint_at(&self, context_commit_oid: &str) -> Result<ContextCheckpoint> {
        let bytes = self
            .repo
            .cat_file(&format!("{context_commit_oid}:checkpoint.json"))?;
        let cp: ContextCheckpoint = serde_json::from_slice(&bytes)?;
        Ok(cp)
    }
}

/// Sanitize a branch name into a single valid Git ref path component.
pub fn sanitize_branch(branch: &str) -> Result<String> {
    let trimmed = branch.trim();
    if trimmed.is_empty() {
        return Err(AghError::InvalidArgument(
            "branch name cannot be empty".to_string(),
        ));
    }

    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            '/' => out.push_str("__"),
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => out.push(ch),
            _ => out.push('-'),
        }
    }

    let cleaned = out.trim_matches('-').to_string();
    if cleaned.is_empty() {
        return Err(AghError::InvalidArgument(format!(
            "branch name '{branch}' cannot be sanitized into a valid ref"
        )));
    }
    Ok(cleaned)
}
