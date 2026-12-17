//! Upstream GitHub promotion bridge (`agh promote`) & Issue sync (`agh sync`) — Phase 2-4 (#13).
//!
//! Imports upstream GitHub Issues into Git-native `refs/agh/issues/<n>` refs with idempotent
//! deduplication, and promotes local multi-commit trial PR branches to upstream GitHub as a
//! single squashed commit with a structured review & verification summary.

#![allow(dead_code)]

use agh_core::error::{AghError, Result};
use agh_core::git_exec::GitRepo;
use agh_core::types::{Issue, IssueState, PullRequest, ReviewDecision, now_unix_secs};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::process::Command;

const ISSUE_REF_PREFIX: &str = "refs/agh/issues/";
const PR_REF_PREFIX: &str = "refs/agh/prs/";
const ISSUE_BLOB_NAME: &str = "issue.json";
const PR_BLOB_NAME: &str = "pr.json";

/// Filter for upstream GitHub issue states during `agh sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum IssueStateFilter {
    #[default]
    Open,
    Closed,
    All,
}

impl IssueStateFilter {
    /// Returns the `gh issue list --state` flag value.
    pub fn as_gh_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }

    /// Checks whether a given `IssueState` matches this filter.
    pub fn matches(self, state: IssueState) -> bool {
        match self {
            Self::Open => state == IssueState::Open,
            Self::Closed => state == IssueState::Closed,
            Self::All => true,
        }
    }
}

/// CLI arguments for `agh sync`.
#[derive(Debug, Args)]
pub struct SyncArgs {
    #[command(subcommand)]
    pub target: SyncTarget,
}

/// Supported sync subcommands.
#[derive(Debug, Subcommand)]
pub enum SyncTarget {
    /// Import upstream GitHub issues into local `refs/agh/issues/<n>`.
    Issues {
        /// Issue state filter (`open`, `closed`, `all`).
        #[arg(long, value_enum, default_value_t = IssueStateFilter::Open)]
        state: IssueStateFilter,
        /// Optional `OWNER/REPO` target passed to `gh -R`.
        #[arg(short = 'R', long)]
        repo: Option<String>,
    },
}

/// CLI arguments for `agh promote <pr_number>`.
#[derive(Debug, Args)]
pub struct PromoteArgs {
    /// Local PR number stored under `refs/agh/prs/<number>`.
    pub pr_number: u64,
    /// Git remote to push the squashed promotion branch to.
    #[arg(long, default_value = "origin")]
    pub remote: String,
    /// Optional custom promotion branch name (defaults to `promote/pr-<n>`).
    #[arg(long)]
    pub branch: Option<String>,
    /// Optional upstream base branch override (defaults to the local PR's `base_branch`).
    #[arg(long)]
    pub base: Option<String>,
    /// Optional upstream PR title override (defaults to the local PR's `title`).
    #[arg(long)]
    pub title: Option<String>,
    /// Optional `OWNER/REPO` target passed to `gh -R`.
    #[arg(short = 'R', long)]
    pub repo: Option<String>,
    /// Open the upstream PR as a draft.
    #[arg(long)]
    pub draft: bool,
    /// Preview the squashed promotion plan without pushing or creating a GitHub PR.
    #[arg(long)]
    pub dry_run: bool,
}

/// Representation of an upstream GitHub Issue returned by [`GhBridge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamIssue {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub state: IssueState,
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Request payload passed to [`GhBridge::create_upstream_pr`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateUpstreamPrRequest {
    pub base_branch: String,
    pub head_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
    #[serde(default)]
    pub labels: Vec<String>,
}

/// Upstream PR creation outcome returned by [`GhBridge::create_upstream_pr`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedUpstreamPr {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
}

/// Abstraction over the upstream GitHub CLI (`gh`) so production code shells out to `gh`
/// while unit/integration tests can inject a deterministic mock without touching GitHub.
pub trait GhBridge {
    /// Fetch upstream issues matching `state_filter`.
    fn list_upstream_issues(&self, state_filter: IssueStateFilter) -> Result<Vec<UpstreamIssue>>;

    /// Create an upstream pull request on GitHub.
    fn create_upstream_pr(&self, request: &CreateUpstreamPrRequest) -> Result<CreatedUpstreamPr>;
}

/// Production [`GhBridge`] implementation backed by the system `gh` CLI.
#[derive(Debug, Clone, Default)]
pub struct SystemGhBridge {
    /// Optional `OWNER/REPO` passed via `-R`.
    pub repo: Option<String>,
    /// Optional working directory for running `gh`.
    pub cwd: Option<PathBuf>,
    /// Maximum number of issues fetched per `gh issue list` call.
    pub limit: Option<u32>,
}

impl SystemGhBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_repo(repo: impl Into<String>) -> Self {
        Self {
            repo: Some(repo.into()),
            ..Self::default()
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    fn run_gh(&self, args: &[String]) -> Result<String> {
        let mut cmd = Command::new("gh");
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        if let Some(repo) = &self.repo {
            validate_git_arg(repo, "repo", true)?;
            cmd.args(["-R", repo]);
        }
        cmd.args(args);

        let output = cmd.output()?;
        if !output.status.success() {
            return Err(AghError::GitCommand {
                cmd: format!("gh {}", args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

#[derive(Debug, Deserialize)]
struct GhLoginDto {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhLabelDto {
    name: String,
}

#[derive(Debug, Deserialize)]
struct GhCliIssueDto {
    number: u64,
    title: String,
    #[serde(default)]
    body: String,
    state: String,
    #[serde(default)]
    author: Option<GhLoginDto>,
    #[serde(default)]
    labels: Vec<GhLabelDto>,
    #[serde(default)]
    assignees: Vec<GhLoginDto>,
    #[serde(default)]
    url: Option<String>,
}

impl GhBridge for SystemGhBridge {
    fn list_upstream_issues(&self, state_filter: IssueStateFilter) -> Result<Vec<UpstreamIssue>> {
        let limit = self.limit.unwrap_or(100).to_string();
        let args = vec![
            "issue".to_string(),
            "list".to_string(),
            "--state".to_string(),
            state_filter.as_gh_str().to_string(),
            "--limit".to_string(),
            limit,
            "--json".to_string(),
            "number,title,body,state,author,labels,assignees,url".to_string(),
        ];
        let stdout = self.run_gh(&args)?;
        let raw: Vec<GhCliIssueDto> = serde_json::from_str(&stdout)?;

        let issues = raw
            .into_iter()
            .map(|dto| {
                let state = match dto.state.to_ascii_uppercase().as_str() {
                    "CLOSED" => IssueState::Closed,
                    _ => IssueState::Open,
                };
                UpstreamIssue {
                    number: dto.number,
                    title: dto.title,
                    body: dto.body,
                    state,
                    author: dto
                        .author
                        .map(|a| a.login)
                        .unwrap_or_else(|| "unknown".to_string()),
                    labels: dto.labels.into_iter().map(|l| l.name).collect(),
                    assignees: dto.assignees.into_iter().map(|a| a.login).collect(),
                    url: dto.url,
                }
            })
            .collect();

        Ok(issues)
    }

    fn create_upstream_pr(&self, request: &CreateUpstreamPrRequest) -> Result<CreatedUpstreamPr> {
        validate_git_arg(&request.base_branch, "base_branch", false)?;
        validate_git_arg(&request.head_branch, "head_branch", false)?;
        let mut args = vec![
            "pr".to_string(),
            "create".to_string(),
            format!("--base={}", request.base_branch),
            format!("--head={}", request.head_branch),
            format!("--title={}", request.title),
            format!("--body={}", request.body),
        ];
        if request.draft {
            args.push("--draft".to_string());
        }
        for label in &request.labels {
            args.push(format!("--label={label}"));
        }

        let stdout = self.run_gh(&args)?;
        let url = stdout
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_string())
            .unwrap_or_default();

        let number = parse_pr_number_from_url(&url);
        Ok(CreatedUpstreamPr { url, number })
    }
}

/// Extract a trailing PR number from a GitHub URL such as `https://github.com/org/repo/pull/42`.
pub fn parse_pr_number_from_url(url: &str) -> Option<u64> {
    let trimmed = url.trim().trim_end_matches('/');
    let mut segments = trimmed.rsplit('/');
    let last = segments.next()?;
    let prev = segments.next()?;
    if prev == "pull" {
        last.parse::<u64>().ok()
    } else {
        None
    }
}

/// Summary of an `agh sync issues` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncIssuesReport {
    pub fetched: usize,
    pub created: Vec<u64>,
    pub updated: Vec<u64>,
    pub unchanged: Vec<u64>,
}

/// Verification outcome summary embedded into the promoted upstream PR body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationSummary {
    pub passed: bool,
    #[serde(default)]
    pub checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// Options controlling [`promote_local_pr`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteOptions {
    pub pr_number: u64,
    pub remote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationSummary>,
    pub draft: bool,
    pub dry_run: bool,
}

impl PromoteOptions {
    pub fn new(pr_number: u64) -> Self {
        Self {
            pr_number,
            remote: "origin".to_string(),
            promotion_branch: None,
            base_branch: None,
            title: None,
            commit_message: None,
            verification: None,
            draft: false,
            dry_run: false,
        }
    }
}

/// Full preview / execution plan for promoting a local PR to upstream GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionPlan {
    pub local_pr_number: u64,
    pub local_head_branch: String,
    pub base_branch: String,
    pub promotion_branch: String,
    pub remote: String,
    pub base_oid: String,
    pub original_head_oid: String,
    pub original_commit_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squashed_commit_oid: Option<String>,
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_issue_number: Option<u64>,
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub dry_run: bool,
}

/// Result returned by [`promote_local_pr`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionResult {
    pub plan: PromotionPlan,
    pub pushed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_pr: Option<CreatedUpstreamPr>,
}

/// Read a materialized local [`Issue`] from `refs/agh/issues/<number>`.
pub fn read_local_issue(repo: &GitRepo, number: u64) -> Result<Issue> {
    let ref_name = format!("{ISSUE_REF_PREFIX}{number}");
    if repo.rev_parse_opt(&ref_name).is_none() {
        return Err(AghError::NotFound {
            kind: "issue".to_string(),
            id: number.to_string(),
        });
    }
    let bytes = read_json_blob_from_ref(
        repo,
        &ref_name,
        &[ISSUE_BLOB_NAME, "state.json", "event.json"],
    )?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Write a local [`Issue`] into `refs/agh/issues/<number>` as a Git commit without touching `HEAD`.
pub fn write_local_issue(repo: &GitRepo, issue: &Issue, reason: &str) -> Result<String> {
    let ref_name = format!("{ISSUE_REF_PREFIX}{}", issue.number);
    let parent_oid = repo.rev_parse_opt(&ref_name);
    let payload = serde_json::to_vec_pretty(issue)?;
    let blob_oid = repo.write_blob(&payload)?;
    let tree_oid = repo.write_single_file_tree(ISSUE_BLOB_NAME, &blob_oid)?;
    let commit_msg = format!(
        "agh issue #{}: {reason}\n\nAgh-Entity: issue\nAgh-Number: {}\n",
        issue.number, issue.number
    );
    let commit_oid = repo.commit_tree(&tree_oid, parent_oid.as_deref(), &commit_msg)?;
    repo.update_ref(&ref_name, &commit_oid, parent_oid.as_deref())?;
    Ok(commit_oid)
}

/// List all local issues stored under `refs/agh/issues/*`, sorted by local issue number.
pub fn list_local_issues(repo: &GitRepo) -> Result<Vec<Issue>> {
    let refs = repo.list_refs(ISSUE_REF_PREFIX)?;
    let mut issues = Vec::new();
    for (ref_name, _oid) in refs {
        if let Some(num_str) = ref_name.strip_prefix(ISSUE_REF_PREFIX)
            && let Ok(num) = num_str.parse::<u64>()
        {
            issues.push(read_local_issue(repo, num)?);
        }
    }
    issues.sort_by_key(|i| i.number);
    Ok(issues)
}

/// Read a materialized local [`PullRequest`] from `refs/agh/prs/<number>`.
pub fn read_local_pr(repo: &GitRepo, number: u64) -> Result<PullRequest> {
    let ref_name = format!("{PR_REF_PREFIX}{number}");
    if repo.rev_parse_opt(&ref_name).is_none() {
        return Err(AghError::NotFound {
            kind: "pull_request".to_string(),
            id: number.to_string(),
        });
    }
    let bytes =
        read_json_blob_from_ref(repo, &ref_name, &[PR_BLOB_NAME, "state.json", "event.json"])?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Write a local [`PullRequest`] into `refs/agh/prs/<number>` as a Git commit without touching `HEAD`.
pub fn write_local_pr(repo: &GitRepo, pr: &PullRequest, reason: &str) -> Result<String> {
    let ref_name = format!("{PR_REF_PREFIX}{}", pr.number);
    let parent_oid = repo.rev_parse_opt(&ref_name);
    let payload = serde_json::to_vec_pretty(pr)?;
    let blob_oid = repo.write_blob(&payload)?;
    let tree_oid = repo.write_single_file_tree(PR_BLOB_NAME, &blob_oid)?;
    let commit_msg = format!(
        "agh pr #{}: {reason}\n\nAgh-Entity: pr\nAgh-Number: {}\n",
        pr.number, pr.number
    );
    let commit_oid = repo.commit_tree(&tree_oid, parent_oid.as_deref(), &commit_msg)?;
    repo.update_ref(&ref_name, &commit_oid, parent_oid.as_deref())?;
    Ok(commit_oid)
}

fn read_json_blob_from_ref(repo: &GitRepo, ref_name: &str, candidates: &[&str]) -> Result<Vec<u8>> {
    let mut last_err = None;
    for candidate in candidates {
        let spec = format!("{ref_name}:{candidate}");
        match repo.cat_file(&spec) {
            Ok(bytes) => return Ok(bytes),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err
        .unwrap_or_else(|| AghError::Storage(format!("no JSON payload found in ref {ref_name}"))))
}

/// Import upstream GitHub issues into `refs/agh/issues/<n>` with `upstream_number` preserved
/// and idempotent deduplication.
///
/// - Issues already imported (matched by `upstream_number`) are skipped if unchanged, or updated
///   in place if their title, body, state, labels, or assignees changed.
/// - Purely local issues (`upstream_number: None`) are never overwritten.
/// - Duplicate upstream numbers within the same upstream batch are deduplicated.
pub fn sync_upstream_issues(
    repo: &GitRepo,
    bridge: &dyn GhBridge,
    state_filter: IssueStateFilter,
) -> Result<SyncIssuesReport> {
    let upstream_raw = bridge.list_upstream_issues(state_filter)?;
    let existing = list_local_issues(repo)?;

    let mut max_local_num = existing.iter().map(|i| i.number).max().unwrap_or(0);
    let mut by_upstream: BTreeMap<u64, Issue> = BTreeMap::new();
    for issue in existing {
        if let Some(up_num) = issue.upstream_number {
            by_upstream.insert(up_num, issue);
        }
    }

    let mut seen_upstream = HashSet::new();
    let mut report = SyncIssuesReport {
        fetched: 0,
        created: Vec::new(),
        updated: Vec::new(),
        unchanged: Vec::new(),
    };

    let now = now_unix_secs();

    for upstream in upstream_raw {
        if !state_filter.matches(upstream.state) {
            continue;
        }
        if !seen_upstream.insert(upstream.number) {
            continue;
        }
        report.fetched += 1;

        if let Some(existing_issue) = by_upstream.get(&upstream.number) {
            let changed = existing_issue.title != upstream.title
                || existing_issue.body != upstream.body
                || existing_issue.state != upstream.state
                || existing_issue.author != upstream.author
                || existing_issue.labels != upstream.labels
                || existing_issue.assignees != upstream.assignees;

            if !changed {
                report.unchanged.push(existing_issue.number);
                continue;
            }

            let mut updated_issue = existing_issue.clone();
            updated_issue.title = upstream.title;
            updated_issue.body = upstream.body;
            updated_issue.state = upstream.state;
            updated_issue.author = upstream.author;
            updated_issue.labels = upstream.labels;
            updated_issue.assignees = upstream.assignees;
            updated_issue.updated_at = now;

            write_local_issue(
                repo,
                &updated_issue,
                &format!("sync upstream #{} (updated)", upstream.number),
            )?;
            report.updated.push(updated_issue.number);
            by_upstream.insert(upstream.number, updated_issue);
        } else {
            let local_number = max_local_num
                .checked_add(1)
                .ok_or_else(|| AghError::Storage("issue sequence overflow".to_string()))?;
            max_local_num = local_number;

            let new_issue = Issue {
                number: local_number,
                title: upstream.title,
                body: upstream.body,
                state: upstream.state,
                author: upstream.author,
                labels: upstream.labels,
                assignees: upstream.assignees,
                comments: Vec::new(),
                upstream_number: Some(upstream.number),
                created_at: now,
                updated_at: now,
            };

            write_local_issue(
                repo,
                &new_issue,
                &format!("sync upstream #{} (created)", upstream.number),
            )?;
            report.created.push(local_number);
            by_upstream.insert(upstream.number, new_issue);
        }
    }

    Ok(report)
}

/// Promote a local multi-commit trial PR to upstream GitHub as a single clean squashed commit.
///
/// - Squashes all commits on the local PR branch since its merge-base with `base_branch` into
///   one clean commit on `promotion_branch` using Git plumbing (`commit-tree` + `update-ref`),
///   leaving `main`, the working tree, and the local trial branch history completely untouched.
/// - Builds a structured upstream PR body summarizing local review rounds, verification status,
///   changed files, and `Closes #<upstream_number>` when linked to a synced upstream issue.
/// - When `options.dry_run` is `true`, returns the full [`PromotionPlan`] without creating the
///   promotion branch, pushing to the remote, or calling [`GhBridge::create_upstream_pr`].
pub fn promote_local_pr(
    repo: &GitRepo,
    bridge: &dyn GhBridge,
    options: PromoteOptions,
) -> Result<PromotionResult> {
    let pr = read_local_pr(repo, options.pr_number)?;

    let base_branch = options
        .base_branch
        .clone()
        .unwrap_or_else(|| pr.base_branch.clone());
    let promotion_branch = options
        .promotion_branch
        .clone()
        .unwrap_or_else(|| format!("promote/pr-{}", pr.number));

    validate_git_arg(&options.remote, "remote", true)?;
    validate_git_arg(&base_branch, "base_branch", false)?;
    validate_git_arg(&promotion_branch, "promotion_branch", false)?;
    validate_git_arg(&pr.head_branch, "head_branch", false)?;
    if promotion_branch == base_branch {
        return Err(AghError::InvalidArgument(format!(
            "promotion branch '{promotion_branch}' must differ from base branch '{base_branch}'"
        )));
    }
    if promotion_branch == pr.head_branch {
        return Err(AghError::InvalidArgument(format!(
            "promotion branch '{promotion_branch}' must differ from local trial branch '{}' to preserve trial history",
            pr.head_branch
        )));
    }

    let base_ref_oid = resolve_branch_oid(repo, &base_branch, pr.base_oid.as_deref())?;
    let head_oid = resolve_branch_oid(repo, &pr.head_branch, pr.head_oid.as_deref())?;

    let merge_base_oid = repo
        .run(&["merge-base", &base_ref_oid, &head_oid])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| base_ref_oid.clone());

    let commit_count_str = repo.run(&[
        "rev-list",
        "--count",
        &format!("{merge_base_oid}..{head_oid}"),
    ])?;
    let original_commit_count: usize = commit_count_str.trim().parse().map_err(|_| {
        AghError::Storage(format!(
            "failed to parse commit count: {}",
            commit_count_str.trim()
        ))
    })?;

    if original_commit_count == 0 {
        return Err(AghError::InvalidArgument(format!(
            "local PR #{} branch '{}' has no commits ahead of '{}'",
            pr.number, pr.head_branch, base_branch
        )));
    }

    let changed_files_raw = repo.run(&[
        "diff",
        "--name-only",
        &format!("{merge_base_oid}..{head_oid}"),
    ])?;
    let changed_files: Vec<String> = changed_files_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    let upstream_issue_number = resolve_upstream_issue_number(repo, &pr);
    let title = options.title.clone().unwrap_or_else(|| pr.title.clone());
    let body = build_upstream_pr_body(
        &pr,
        original_commit_count,
        &changed_files,
        options.verification.as_ref(),
        upstream_issue_number,
    );

    let mut plan = PromotionPlan {
        local_pr_number: pr.number,
        local_head_branch: pr.head_branch.clone(),
        base_branch: base_branch.clone(),
        promotion_branch: promotion_branch.clone(),
        remote: options.remote.clone(),
        base_oid: merge_base_oid.clone(),
        original_head_oid: head_oid.clone(),
        original_commit_count,
        squashed_commit_oid: None,
        changed_files,
        upstream_issue_number,
        title: title.clone(),
        body: body.clone(),
        draft: options.draft,
        dry_run: options.dry_run,
    };

    if options.dry_run {
        return Ok(PromotionResult {
            plan,
            pushed: false,
            upstream_pr: None,
        });
    }

    let head_tree_oid = repo
        .run(&["rev-parse", &format!("{head_oid}^{{tree}}")])?
        .trim()
        .to_string();

    let squash_commit_msg = options.commit_message.clone().unwrap_or_else(|| {
        let mut msg = format!("{title}\n\n");
        msg.push_str(&format!(
            "Promoted from local agh PR #{} ({original_commit_count} local commits squashed).\n",
            pr.number
        ));
        if let Some(up_num) = upstream_issue_number {
            msg.push_str(&format!("\nCloses #{up_num}\n"));
        }
        msg
    });

    let squashed_oid =
        repo.commit_tree(&head_tree_oid, Some(&merge_base_oid), &squash_commit_msg)?;
    let promo_ref = format!("refs/heads/{promotion_branch}");
    repo.update_ref(&promo_ref, &squashed_oid, None)?;
    plan.squashed_commit_oid = Some(squashed_oid);

    let refspec = format!("{promo_ref}:{promo_ref}");
    repo.run(&["push", &options.remote, &refspec])?;

    let created = bridge.create_upstream_pr(&CreateUpstreamPrRequest {
        base_branch,
        head_branch: promotion_branch,
        title,
        body,
        draft: options.draft,
        labels: pr.labels.clone(),
    })?;

    Ok(PromotionResult {
        plan,
        pushed: true,
        upstream_pr: Some(created),
    })
}

fn resolve_branch_oid(repo: &GitRepo, branch: &str, fallback_oid: Option<&str>) -> Result<String> {
    let head_ref = format!("refs/heads/{branch}");
    if let Some(oid) = repo.rev_parse_opt(&head_ref) {
        return Ok(oid);
    }
    if let Some(oid) = repo.rev_parse_opt(branch) {
        return Ok(oid);
    }
    if let Some(fallback) = fallback_oid
        && let Some(oid) = repo.rev_parse_opt(fallback)
    {
        return Ok(oid);
    }
    Err(AghError::NotFound {
        kind: "git_branch".to_string(),
        id: branch.to_string(),
    })
}

fn resolve_upstream_issue_number(repo: &GitRepo, pr: &PullRequest) -> Option<u64> {
    let local_issue_num = pr.linked_issue?;
    let issue = read_local_issue(repo, local_issue_num).ok()?;
    issue.upstream_number
}

/// Build a clean, structured upstream GitHub PR body summarizing local review rounds,
/// verification status, changed files, and linked issue closure.
pub fn build_upstream_pr_body(
    pr: &PullRequest,
    original_commit_count: usize,
    changed_files: &[String],
    verification: Option<&VerificationSummary>,
    upstream_issue_number: Option<u64>,
) -> String {
    let mut sections = Vec::new();

    if let Some(up_num) = upstream_issue_number {
        sections.push(format!("Closes #{up_num}"));
    }

    let trimmed_body = pr.body.trim();
    if !trimmed_body.is_empty() {
        sections.push(trimmed_body.to_string());
    }

    // Local Review Summary
    let approved = pr
        .reviews
        .iter()
        .filter(|r| r.decision == ReviewDecision::Approved)
        .count();
    let changes_requested = pr
        .reviews
        .iter()
        .filter(|r| r.decision == ReviewDecision::ChangesRequested)
        .count();
    let commented = pr
        .reviews
        .iter()
        .filter(|r| r.decision == ReviewDecision::Commented)
        .count();

    let mut review_section = String::from("## Local Review Summary\n");
    review_section.push_str(&format!(
        "- **Local PR**: #{} (`{}` -> `{}`)\n",
        pr.number, pr.head_branch, pr.base_branch
    ));
    review_section.push_str(&format!(
        "- **History**: Squashed {original_commit_count} local trial commit(s) into 1 clean commit\n"
    ));
    review_section.push_str(&format!(
        "- **Review Rounds**: {} total ({approved} approved, {changes_requested} changes requested, {commented} commented)\n",
        pr.reviews.len()
    ));
    for (idx, review) in pr.reviews.iter().enumerate() {
        let verdict = match review.decision {
            ReviewDecision::Approved => "APPROVED",
            ReviewDecision::ChangesRequested => "CHANGES_REQUESTED",
            ReviewDecision::Commented => "COMMENTED",
        };
        let summary_line = review
            .body
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(no comment)");
        review_section.push_str(&format!(
            "  - Round {} (`{}` — {}): {}\n",
            idx + 1,
            review.author,
            verdict,
            summary_line
        ));
    }
    sections.push(review_section.trim_end().to_string());

    // Verification Status
    let mut verify_section = String::from("## Verification Status\n");
    match verification {
        Some(v) => {
            let status_label = if v.passed { "PASSED" } else { "FAILED" };
            verify_section.push_str(&format!("- **Result**: {status_label}\n"));
            for check in &v.checks {
                verify_section.push_str(&format!("- {check}\n"));
            }
            if let Some(notes) = &v.notes
                && !notes.trim().is_empty()
            {
                verify_section.push_str(&format!("- **Notes**: {}\n", notes.trim()));
            }
        }
        None => {
            verify_section.push_str("- **Result**: Not reported\n");
        }
    }
    sections.push(verify_section.trim_end().to_string());

    // Changed Files
    if !changed_files.is_empty() {
        let mut files_section = String::from("## Changed Files\n");
        for path in changed_files {
            files_section.push_str(&format!("- `{path}`\n"));
        }
        sections.push(files_section.trim_end().to_string());
    }

    sections.join("\n\n")
}

/// Format a human-readable `--dry-run` preview of a [`PromotionPlan`].
pub fn format_promotion_plan_preview(plan: &PromotionPlan) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "[dry-run] Promotion Plan for local PR #{}\n",
        plan.local_pr_number
    ));
    out.push_str(&format!("  Remote:           {}\n", plan.remote));
    out.push_str(&format!("  Base branch:      {}\n", plan.base_branch));
    out.push_str(&format!(
        "  Trial branch:     {} ({} commits)\n",
        plan.local_head_branch, plan.original_commit_count
    ));
    out.push_str(&format!(
        "  Promotion branch: {} (1 squashed commit)\n",
        plan.promotion_branch
    ));
    out.push_str(&format!("  Title:            {}\n", plan.title));
    if let Some(up_num) = plan.upstream_issue_number {
        out.push_str(&format!("  Linked upstream:  #{up_num}\n"));
    }
    out.push_str(&format!(
        "  Changed files:    {}\n",
        plan.changed_files.len()
    ));
    out.push_str("\n--- Upstream PR Body Preview ---\n");
    out.push_str(&plan.body);
    out.push('\n');
    out
}

fn validate_git_arg(value: &str, field: &str, reject_whitespace: bool) -> Result<()> {
    if value.trim().is_empty() {
        return Err(AghError::InvalidArgument(format!(
            "{field} must not be empty"
        )));
    }
    if value.starts_with('-') {
        return Err(AghError::InvalidArgument(format!(
            "{field} must not start with '-': {value}"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(AghError::InvalidArgument(format!(
            "{field} must not contain control characters"
        )));
    }
    if reject_whitespace && value.chars().any(char::is_whitespace) {
        return Err(AghError::InvalidArgument(format!(
            "{field} must not contain whitespace"
        )));
    }
    Ok(())
}
