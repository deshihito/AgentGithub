//! Isolated Git worktree lifecycle manager (Phase 1-5, #9).
//!
//! Spawns, lists, and safely cleans up agent worktrees under
//! `<git-common-dir>/agh/worktrees/<sanitized_branch>`.

use agh_core::git_exec::validate_git_ref_arg;
use agh_core::{AghError, GitRepo, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Subdirectory under `.git/agh/` that holds managed agent worktrees.
pub const WORKTREES_SUBDIR: &str = "worktrees";

/// Metadata describing an active AgentGithub-managed Git worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub branch: String,
    pub path: PathBuf,
    pub head_oid: Option<String>,
}

/// Manages isolated Git worktrees for parallel agent PR execution.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo: GitRepo,
}

impl WorktreeManager {
    /// Create a new `WorktreeManager` bound to `repo`.
    pub fn new(repo: GitRepo) -> Self {
        Self { repo }
    }

    /// Borrow the underlying `GitRepo`.
    pub fn repo(&self) -> &GitRepo {
        &self.repo
    }

    /// Root directory where managed worktrees are created: `.git/agh/worktrees`.
    pub fn worktrees_root(&self) -> PathBuf {
        self.repo.agh_dir().join(WORKTREES_SUBDIR)
    }

    /// Compute the deterministic worktree directory path for `branch`.
    pub fn worktree_path(&self, branch: &str) -> Result<PathBuf> {
        let sanitized = sanitize_branch_name(branch)?;
        Ok(self.worktrees_root().join(sanitized))
    }

    /// Spawn an isolated worktree at `.git/agh/worktrees/<sanitized_branch>`.
    ///
    /// - If `refs/heads/<branch>` does not exist, creates it from `base_ref`.
    /// - If the branch already exists and is already checked out at the managed
    ///   worktree path, returns the existing `WorktreeInfo` idempotently.
    pub fn spawn_worktree(&self, branch: &str, base_ref: &str) -> Result<WorktreeInfo> {
        validate_git_ref_arg(branch)?;
        validate_git_ref_arg(base_ref)?;

        let wt_path = self.worktree_path(branch)?;
        let root = self.worktrees_root();
        std::fs::create_dir_all(&root)?;

        // Check if this branch already has an active managed worktree.
        if let Some(existing) = self
            .list_worktrees()?
            .into_iter()
            .find(|w| w.branch == branch)
        {
            return Ok(existing);
        }

        let wt_path_str = wt_path
            .to_str()
            .ok_or_else(|| AghError::InvalidArgument("non-UTF-8 worktree path".to_string()))?;

        let branch_ref = format!("refs/heads/{branch}");
        let branch_exists = self.repo.rev_parse_opt(&branch_ref).is_some();

        if branch_exists {
            self.repo.run(&["worktree", "add", wt_path_str, branch])?;
        } else {
            self.repo
                .run(&["worktree", "add", "-b", branch, wt_path_str, base_ref])?;
        }

        let head_oid = self.repo.rev_parse_opt(&branch_ref);
        let canonical_path = std::fs::canonicalize(&wt_path).unwrap_or(wt_path);
        Ok(WorktreeInfo {
            branch: branch.to_string(),
            path: canonical_path,
            head_oid,
        })
    }

    /// List all active worktrees managed under `.git/agh/worktrees/`.
    pub fn list_worktrees(&self) -> Result<Vec<WorktreeInfo>> {
        let output = self.repo.run(&["worktree", "list", "--porcelain"])?;
        let root = self.worktrees_root();
        let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());

        let mut results = Vec::new();
        let mut current_path: Option<PathBuf> = None;
        let mut current_head: Option<String> = None;
        let mut current_branch: Option<String> = None;

        let flush = |path_opt: &mut Option<PathBuf>,
                     head_opt: &mut Option<String>,
                     branch_opt: &mut Option<String>,
                     out: &mut Vec<WorktreeInfo>| {
            if let Some(wt_path) = path_opt.take() {
                let head_oid = head_opt.take();
                let branch = branch_opt.take().unwrap_or_default();
                let canonical_wt = std::fs::canonicalize(&wt_path).unwrap_or(wt_path);
                if is_under_root(&canonical_wt, &canonical_root, &root) {
                    out.push(WorktreeInfo {
                        branch,
                        path: canonical_wt,
                        head_oid,
                    });
                }
            } else {
                *head_opt = None;
                *branch_opt = None;
            }
        };

        for line in output.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                flush(
                    &mut current_path,
                    &mut current_head,
                    &mut current_branch,
                    &mut results,
                );
                continue;
            }
            if let Some(p) = trimmed.strip_prefix("worktree ") {
                current_path = Some(PathBuf::from(p));
            } else if let Some(h) = trimmed.strip_prefix("HEAD ") {
                current_head = Some(h.to_string());
            } else if let Some(b) = trimmed.strip_prefix("branch ") {
                let short = b.strip_prefix("refs/heads/").unwrap_or(b);
                current_branch = Some(short.to_string());
            }
        }
        flush(
            &mut current_path,
            &mut current_head,
            &mut current_branch,
            &mut results,
        );

        results.sort_by(|a, b| a.branch.cmp(&b.branch).then_with(|| a.path.cmp(&b.path)));
        Ok(results)
    }

    /// Safely remove the managed worktree for `branch`, prune stale worktree
    /// metadata, and optionally delete `refs/heads/<branch>`.
    ///
    /// Returns `Ok(true)` if a managed worktree existed and was removed, or
    /// `Ok(false)` if no worktree existed for `branch`.
    pub fn cleanup_worktree(&self, branch: &str, delete_branch: bool) -> Result<bool> {
        validate_git_ref_arg(branch)?;

        let mut removed = false;

        let active_path = self
            .list_worktrees()?
            .into_iter()
            .find(|w| w.branch == branch)
            .map(|w| w.path);

        let fallback_path = self.worktree_path(branch)?;
        let target_path = active_path.or_else(|| fallback_path.exists().then_some(fallback_path));

        if let Some(path) = target_path
            && let Some(path_str) = path.to_str()
        {
            // Use `--force` so untracked build files or dirty state never block cleanup.
            if self
                .repo
                .run(&["worktree", "remove", "--force", path_str])
                .is_err()
                && path.exists()
            {
                std::fs::remove_dir_all(&path)?;
            }
            removed = true;
        }

        // Always prune dangling git worktree metadata.
        self.repo.run(&["worktree", "prune"])?;

        if delete_branch {
            let branch_ref = format!("refs/heads/{branch}");
            if self.repo.rev_parse_opt(&branch_ref).is_some() {
                self.repo.run(&["branch", "-D", "--", branch])?;
            }
        }

        Ok(removed)
    }
}

/// Sanitize a Git branch name into a safe single directory component under `.git/agh/worktrees/`.
pub fn sanitize_branch_name(branch: &str) -> Result<String> {
    let trimmed = branch.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(AghError::InvalidArgument(format!(
            "invalid branch name for worktree: '{branch}'"
        )));
    }

    let mut out = String::with_capacity(trimmed.len());
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }

    let cleaned = out.trim_matches(|c| c == '-' || c == '.').to_string();
    if cleaned.is_empty() {
        return Err(AghError::InvalidArgument(format!(
            "branch name '{branch}' sanitizes to empty directory name"
        )));
    }
    Ok(cleaned)
}

fn is_under_root(candidate: &Path, canonical_root: &Path, raw_root: &Path) -> bool {
    candidate.starts_with(canonical_root) || candidate.starts_with(raw_root)
}
