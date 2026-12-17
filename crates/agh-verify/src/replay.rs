//! Pairwise speculative 3-way merge replay engine — Phase 3-3 (#16).
//!
//! Uses headless `git merge-tree --write-tree --name-only` so neither the working tree
//! nor the Git index is ever touched.

use agh_core::{AghError, GitRepo, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::process::Command;
use std::time::Instant;

/// Result of a headless 3-way speculative merge replay between two Git revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairReplayReport {
    pub head_a: String,
    pub head_b: String,
    pub clean: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_tree_oid: Option<String>,
    #[serde(default)]
    pub conflicted_files: Vec<String>,
    #[serde(default)]
    pub structural_conflicts: Vec<String>,
    #[serde(default)]
    pub authored_files_a: Vec<String>,
    #[serde(default)]
    pub authored_files_b: Vec<String>,
    pub authored_files_overlap: bool,
    pub zero_overlap_lineage_conflict: bool,
    pub elapsed_ms: u64,
}

/// Replay result for a single active PR against the target integration base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseReplayEntry {
    pub pr_number: u64,
    pub head_ref: String,
    pub report: PairReplayReport,
}

/// Replay result for an unordered pair of active PRs `(pr_a, pr_b)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairwiseReplayEntry {
    pub pr_a: u64,
    pub pr_b: u64,
    pub report: PairReplayReport,
}

/// Aggregate report across all base checks and all pairwise PR combinations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReplayReport {
    pub target_base: String,
    pub base_checks: Vec<BaseReplayEntry>,
    pub pairwise_checks: Vec<PairwiseReplayEntry>,
    pub total_conflicts: usize,
    pub zero_overlap_conflicts: usize,
    pub elapsed_ms: u64,
}

/// Stateless engine for headless pairwise 3-way merge replay via `git merge-tree`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MergeReplayEngine;

impl MergeReplayEngine {
    pub fn new() -> Self {
        Self
    }

    /// Perform a headless 3-way merge replay between `head_a` and `head_b` without
    /// mutating the working tree or index.
    pub fn replay_pair(repo: &GitRepo, head_a: &str, head_b: &str) -> Result<PairReplayReport> {
        validate_git_rev(head_a, "head_a")?;
        validate_git_rev(head_b, "head_b")?;
        let start = Instant::now();

        let output = Command::new("git")
            .current_dir(repo.root())
            .args(["merge-tree", "--write-tree", "--name-only", head_a, head_b])
            .output()?;

        let code = output.status.code().unwrap_or(-1);
        let clean = match code {
            0 => true,
            1 => false,
            _ => {
                return Err(AghError::GitCommand {
                    cmd: format!("git merge-tree --write-tree --name-only {head_a} {head_b}"),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                });
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (merged_tree_oid, conflicted_files, structural_conflicts) =
            parse_merge_tree_output(&stdout, clean);

        let authored_files_a = authored_files_for_commit(repo, head_a)?;
        let authored_files_b = authored_files_for_commit(repo, head_b)?;

        let set_a: BTreeSet<&str> = authored_files_a.iter().map(String::as_str).collect();
        let authored_files_overlap = authored_files_b
            .iter()
            .any(|path| set_a.contains(path.as_str()));
        let zero_overlap_lineage_conflict = !clean && !authored_files_overlap;

        let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(PairReplayReport {
            head_a: head_a.to_string(),
            head_b: head_b.to_string(),
            clean,
            merged_tree_oid,
            conflicted_files,
            structural_conflicts,
            authored_files_a,
            authored_files_b,
            authored_files_overlap,
            zero_overlap_lineage_conflict,
            elapsed_ms,
        })
    }

    /// Replay every active PR against `target_base` AND every pairwise `(pr_i, pr_j)` combination.
    pub fn replay_all_active_prs(
        repo: &GitRepo,
        target_base: &str,
        active_prs: &[(u64, String)],
    ) -> Result<BatchReplayReport> {
        validate_git_rev(target_base, "base_ref")?;
        for (_, head_ref) in active_prs {
            validate_git_rev(head_ref, "head_ref")?;
        }
        let start = Instant::now();
        let mut base_checks = Vec::with_capacity(active_prs.len());
        let pair_count = active_prs
            .len()
            .saturating_mul(active_prs.len().saturating_sub(1))
            / 2;
        let mut pairwise_checks = Vec::with_capacity(pair_count);

        let mut total_conflicts = 0usize;
        let mut zero_overlap_conflicts = 0usize;

        for (pr_number, head_ref) in active_prs {
            let report = Self::replay_pair(repo, target_base, head_ref)?;
            if !report.clean {
                total_conflicts += 1;
            }
            if report.zero_overlap_lineage_conflict {
                zero_overlap_conflicts += 1;
            }
            base_checks.push(BaseReplayEntry {
                pr_number: *pr_number,
                head_ref: head_ref.clone(),
                report,
            });
        }

        for i in 0..active_prs.len() {
            for j in (i + 1)..active_prs.len() {
                let (pr_a, ref head_a) = active_prs[i];
                let (pr_b, ref head_b) = active_prs[j];
                let report = Self::replay_pair(repo, head_a, head_b)?;
                if !report.clean {
                    total_conflicts += 1;
                }
                if report.zero_overlap_lineage_conflict {
                    zero_overlap_conflicts += 1;
                }
                pairwise_checks.push(PairwiseReplayEntry { pr_a, pr_b, report });
            }
        }

        let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(BatchReplayReport {
            target_base: target_base.to_string(),
            base_checks,
            pairwise_checks,
            total_conflicts,
            zero_overlap_conflicts,
            elapsed_ms,
        })
    }
}

/// Convenience wrapper for [`MergeReplayEngine::replay_pair`].
pub fn replay_pair(repo: &GitRepo, head_a: &str, head_b: &str) -> Result<PairReplayReport> {
    MergeReplayEngine::replay_pair(repo, head_a, head_b)
}

/// Convenience wrapper for [`MergeReplayEngine::replay_all_active_prs`].
pub fn replay_all_active_prs(
    repo: &GitRepo,
    target_base: &str,
    active_prs: &[(u64, String)],
) -> Result<BatchReplayReport> {
    MergeReplayEngine::replay_all_active_prs(repo, target_base, active_prs)
}

fn parse_merge_tree_output(
    stdout: &str,
    clean: bool,
) -> (Option<String>, Vec<String>, Vec<String>) {
    let mut lines = stdout.lines();
    let merged_tree_oid = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit()))
        .map(ToString::to_string);

    let mut conflicted_files = Vec::new();
    let mut structural_conflicts = Vec::new();

    if !clean {
        let mut in_messages = false;
        for line in lines {
            let trimmed = line.trim();
            if !in_messages {
                if trimmed.is_empty() {
                    in_messages = true;
                } else {
                    conflicted_files.push(trimmed.to_string());
                }
            } else if let Some(rest) = trimmed.strip_prefix("CONFLICT (")
                && let Some((kind, _)) = rest.split_once("):")
            {
                let kind_lower = kind.trim().to_ascii_lowercase();
                if kind_lower != "content" {
                    structural_conflicts.push(trimmed.to_string());
                }
            }
        }
    }

    conflicted_files.sort();
    conflicted_files.dedup();
    structural_conflicts.sort();
    structural_conflicts.dedup();

    (merged_tree_oid, conflicted_files, structural_conflicts)
}

/// Return sorted unique file paths directly authored by `rev` (relative to its first parent).
fn validate_git_rev(rev: &str, label: &str) -> Result<()> {
    if rev.trim().is_empty() || rev.starts_with('-') || rev.chars().any(char::is_control) {
        return Err(AghError::InvalidArgument(format!(
            "invalid git {label}: {rev:?}"
        )));
    }
    Ok(())
}

fn authored_files_for_commit(repo: &GitRepo, rev: &str) -> Result<Vec<String>> {
    validate_git_rev(rev, "rev")?;
    let out = repo.run(&[
        "diff-tree",
        "--root",
        "--no-commit-id",
        "--name-only",
        "-r",
        "-m",
        "--first-parent",
        rev,
    ])?;
    let mut files: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}
