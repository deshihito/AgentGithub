//! `gh`-compatible PR CLI with Worktree isolation (Phase 1-5, #9).
//!
//! Stores and reads local Pull Requests self-containedly under `refs/agh/prs/<n>`
//! via `GitRepo` plumbing and integrates `WorktreeManager` for isolated branch
//! worktrees and automatic cleanup on merge/close.

#![allow(dead_code)]

use agh_core::hooks::{HookEngine, HookEvent, HookOutcome, HookRunResult};
use agh_core::types::{Comment, PrReview, PrState, PullRequest, ReviewDecision, now_unix_secs};
use agh_core::{AghError, GitRepo, Result};
use agh_intent::worktree::WorktreeManager;
use clap::{Args, Parser, Subcommand};

/// Git ref prefix for materialized local Pull Requests.
pub const PRS_REF_PREFIX: &str = "refs/agh/prs/";

/// Standalone `clap` wrapper for `agh pr ...` parsing and testing.
#[derive(Debug, Parser)]
#[command(
    name = "pr",
    about = "Manage local Pull Requests with worktree isolation"
)]
pub struct PrCli {
    #[command(subcommand)]
    pub command: PrCommand,
}

/// Top-level `gh pr`-compatible subcommands.
#[derive(Debug, Subcommand)]
pub enum PrCommand {
    /// Create a new local Pull Request (spawning an isolated worktree if needed).
    Create(PrCreateArgs),
    /// List Pull Requests filtered by state.
    List(PrListArgs),
    /// View a single Pull Request with reviews and comments.
    View(PrViewArgs),
    /// Show the unified Git diff for a Pull Request.
    Diff(PrDiffArgs),
    /// Submit a review (optionally with an inline `file:line` comment) on a Pull Request.
    Review(PrReviewArgs),
    /// Merge a Pull Request (`--merge`, `--squash`, or `--rebase`) and clean up its worktree.
    Merge(PrMergeArgs),
    /// Close an open Pull Request and clean up its managed worktree.
    Close(PrCloseArgs),
}

#[derive(Debug, Args)]
pub struct PrCreateArgs {
    /// Target base branch for the Pull Request.
    #[arg(long, default_value = "main")]
    pub base: String,

    /// Source head branch for the Pull Request.
    #[arg(long)]
    pub head: Option<String>,

    /// Pull Request title.
    #[arg(long)]
    pub title: String,

    /// Pull Request body description.
    #[arg(long, default_value = "")]
    pub body: String,

    /// Optional linked Issue number.
    #[arg(long)]
    pub issue: Option<u64>,
}

#[derive(Debug, Args)]
pub struct PrListArgs {
    /// Filter by PR state: `open`, `merged`, `closed`, or `all`.
    #[arg(long, default_value = "open")]
    pub state: String,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PrViewArgs {
    /// Pull Request number.
    pub number: u64,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PrDiffArgs {
    /// Pull Request number.
    pub number: u64,
}

#[derive(Debug, Args)]
pub struct PrReviewArgs {
    /// Pull Request number.
    pub number: u64,

    /// Approve the Pull Request.
    #[arg(long, conflicts_with_all = ["request_changes", "comment"])]
    pub approve: bool,

    /// Request changes on the Pull Request.
    #[arg(long, conflicts_with_all = ["approve", "comment"])]
    pub request_changes: bool,

    /// Leave a general or inline comment review.
    #[arg(long, conflicts_with_all = ["approve", "request_changes"])]
    pub comment: bool,

    /// Review summary or inline comment body.
    #[arg(long, default_value = "")]
    pub body: String,

    /// File path for an inline review comment.
    #[arg(long)]
    pub path: Option<String>,

    /// 1-indexed line number for an inline review comment.
    #[arg(long)]
    pub line: Option<u32>,
}

#[derive(Debug, Args)]
pub struct PrMergeArgs {
    /// Pull Request number.
    pub number: u64,

    /// Create a merge commit (`--no-ff`).
    #[arg(long, conflicts_with_all = ["squash", "rebase"])]
    pub merge: bool,

    /// Squash all PR commits into a single commit on the base branch.
    #[arg(long, conflicts_with_all = ["merge", "rebase"])]
    pub squash: bool,

    /// Replay PR commits linearly onto the base branch.
    #[arg(long, conflicts_with_all = ["merge", "squash"])]
    pub rebase: bool,

    /// Delete the local head branch after merging.
    #[arg(long)]
    pub delete_branch: bool,

    /// Skip automatic conflict replay and clean-room verification gates before merging.
    #[arg(long, default_value_t = false)]
    pub skip_verify: bool,
}

#[derive(Debug, Args)]
pub struct PrCloseArgs {
    /// Pull Request number.
    pub number: u64,

    /// Delete the local head branch when closing.
    #[arg(long)]
    pub delete_branch: bool,
}

/// Dispatch and execute a `PrCommand`, returning formatted CLI output.
pub fn execute(repo: &GitRepo, cmd: &PrCommand) -> Result<String> {
    match cmd {
        PrCommand::Create(args) => handle_create(repo, args),
        PrCommand::List(args) => handle_list(repo, args),
        PrCommand::View(args) => handle_view(repo, args),
        PrCommand::Diff(args) => handle_diff(repo, args),
        PrCommand::Review(args) => handle_review(repo, args),
        PrCommand::Merge(args) => handle_merge(repo, args),
        PrCommand::Close(args) => handle_close(repo, args),
    }
}

fn handle_create(repo: &GitRepo, args: &PrCreateArgs) -> Result<String> {
    validate_branch_name(&args.base, "base")?;

    let head = match &args.head {
        Some(h) if !h.trim().is_empty() => h.trim().to_string(),
        _ => {
            if let Some(issue_num) = args.issue {
                format!("agh/issue-{issue_num}")
            } else {
                let current = repo.run(&["rev-parse", "--abbrev-ref", "HEAD"])?;
                let branch = current.trim().to_string();
                if branch.is_empty() || branch == "HEAD" || branch == args.base {
                    return Err(AghError::InvalidArgument(
                        "specify --head <branch> (or --issue <num>) when creating a PR from the base branch"
                            .to_string(),
                    ));
                }
                branch
            }
        }
    };

    validate_branch_name(&head, "head")?;

    if head == args.base {
        return Err(AghError::InvalidArgument(format!(
            "head branch '{head}' must differ from base branch '{}'",
            args.base
        )));
    }

    let base_oid = repo.rev_parse_opt(&args.base).ok_or_else(|| {
        AghError::InvalidArgument(format!("base branch '{}' does not exist", args.base))
    })?;

    let wt_manager = WorktreeManager::new(repo.clone());
    let worktree_path = resolve_or_spawn_worktree(&wt_manager, repo, &head, &args.base)?;

    let head_oid = repo.rev_parse_opt(&format!("refs/heads/{head}"));
    let number = next_pr_number(repo)?;
    let now = now_unix_secs();
    let author = resolve_git_author(repo);

    let pr = PullRequest {
        number,
        title: args.title.clone(),
        body: args.body.clone(),
        state: PrState::Open,
        author,
        base_branch: args.base.clone(),
        head_branch: head.clone(),
        base_oid: Some(base_oid),
        head_oid,
        worktree_path: worktree_path.map(|p| p.display().to_string()),
        linked_issue: args.issue,
        labels: Vec::new(),
        reviews: Vec::new(),
        comments: Vec::new(),
        conflict_peers: Vec::new(),
        created_at: now,
        updated_at: now,
    };

    save_pr(repo, &pr, &format!("pr create #{number}: {}", pr.title))?;
    dispatch_auto_hooks(
        repo,
        HookEvent::OnPrOpened,
        &format!("pr-{}", pr.number),
        [
            ("AGH_PR_NUMBER", pr.number.to_string()),
            ("AGH_PR_BRANCH", pr.head_branch.clone()),
            ("AGH_BASE_BRANCH", pr.base_branch.clone()),
        ],
    )?;
    Ok(format!(
        "Created PR #{}: {} ({} -> {})",
        pr.number, pr.title, pr.head_branch, pr.base_branch
    ))
}

fn handle_list(repo: &GitRepo, args: &PrListArgs) -> Result<String> {
    let filter_state = parse_pr_state_filter(&args.state)?;
    let mut prs = list_all_prs(repo)?;
    if let Some(expected) = filter_state {
        prs.retain(|pr| pr.state == expected);
    }

    if args.json {
        return Ok(serde_json::to_string_pretty(&prs)?);
    }

    if prs.is_empty() {
        return Ok("No pull requests match the filter.".to_string());
    }

    let mut lines = Vec::with_capacity(prs.len());
    for pr in prs {
        lines.push(format!(
            "#{}\t{:?}\t{}\t({} -> {})",
            pr.number, pr.state, pr.title, pr.head_branch, pr.base_branch
        ));
    }
    Ok(lines.join("\n"))
}

fn handle_view(repo: &GitRepo, args: &PrViewArgs) -> Result<String> {
    let pr = load_pr(repo, args.number)?;
    if args.json {
        return Ok(serde_json::to_string_pretty(&pr)?);
    }

    let mut out = format!(
        "PR #{}: {}\nState: {:?}\nBranches: {} -> {}\nAuthor: {}\n",
        pr.number, pr.title, pr.state, pr.head_branch, pr.base_branch, pr.author
    );
    if let Some(issue) = pr.linked_issue {
        out.push_str(&format!("Linked Issue: #{issue}\n"));
    }
    if let Some(wt) = &pr.worktree_path {
        out.push_str(&format!("Worktree: {wt}\n"));
    }
    if !pr.body.is_empty() {
        out.push_str(&format!("\n{}\n", pr.body));
    }
    if !pr.reviews.is_empty() {
        out.push_str(&format!("\nReviews ({}):\n", pr.reviews.len()));
        for r in &pr.reviews {
            out.push_str(&format!(
                "  - [{:?}] {}: {}\n",
                r.decision, r.author, r.body
            ));
            for c in &r.inline_comments {
                let loc = match (&c.path, c.line) {
                    (Some(p), Some(l)) => format!("{p}:{l}"),
                    (Some(p), None) => p.clone(),
                    _ => "inline".to_string(),
                };
                out.push_str(&format!("      @ {loc}: {}\n", c.body));
            }
        }
    }
    Ok(out)
}

fn handle_diff(repo: &GitRepo, args: &PrDiffArgs) -> Result<String> {
    let pr = load_pr(repo, args.number)?;
    validate_branch_name(&pr.base_branch, "base")?;
    validate_branch_name(&pr.head_branch, "head")?;
    let base_ref = repo
        .rev_parse_opt(&format!("refs/heads/{}", pr.base_branch))
        .or_else(|| pr.base_oid.clone())
        .ok_or_else(|| {
            AghError::InvalidArgument(format!("cannot resolve base ref '{}'", pr.base_branch))
        })?;

    let head_ref = repo
        .rev_parse_opt(&format!("refs/heads/{}", pr.head_branch))
        .or_else(|| pr.head_oid.clone())
        .ok_or_else(|| {
            AghError::InvalidArgument(format!("cannot resolve head ref '{}'", pr.head_branch))
        })?;

    validate_branch_name(&base_ref, "base")?;
    validate_branch_name(&head_ref, "head")?;
    let range = format!("{base_ref}...{head_ref}");
    repo.run(&["diff", &range])
}

fn handle_review(repo: &GitRepo, args: &PrReviewArgs) -> Result<String> {
    if args.line.is_some() && args.path.is_none() {
        return Err(AghError::InvalidArgument(
            "--line requires --path to be specified".to_string(),
        ));
    }

    let mut pr = load_pr(repo, args.number)?;
    let decision = if args.approve {
        ReviewDecision::Approved
    } else if args.request_changes {
        ReviewDecision::ChangesRequested
    } else {
        ReviewDecision::Commented
    };

    let now = now_unix_secs();
    let author = resolve_git_author(repo);
    let review_id = pr.reviews.len() as u64 + 1;

    let mut inline_comments = Vec::new();
    if args.path.is_some() || args.line.is_some() {
        let comment_id = (pr.comments.len()
            + pr.reviews
                .iter()
                .map(|r| r.inline_comments.len())
                .sum::<usize>()) as u64
            + 1;
        inline_comments.push(Comment {
            id: comment_id,
            author: author.clone(),
            body: args.body.clone(),
            created_at: now,
            path: args.path.clone(),
            line: args.line,
            resolved: false,
        });
    }

    pr.reviews.push(PrReview {
        id: review_id,
        author,
        decision,
        body: args.body.clone(),
        created_at: now,
        inline_comments,
    });
    pr.updated_at = now;

    save_pr(
        repo,
        &pr,
        &format!("pr review #{} ({:?})", pr.number, decision),
    )?;
    dispatch_auto_hooks(
        repo,
        HookEvent::OnReviewSubmitted,
        &format!("pr-{}", pr.number),
        [
            ("AGH_PR_NUMBER", pr.number.to_string()),
            ("AGH_PR_BRANCH", pr.head_branch.clone()),
        ],
    )?;
    Ok(format!(
        "Submitted {:?} review #{} on PR #{}",
        decision, review_id, pr.number
    ))
}

fn handle_merge(repo: &GitRepo, args: &PrMergeArgs) -> Result<String> {
    let mut pr = load_pr(repo, args.number)?;
    if pr.state != PrState::Open {
        return Err(AghError::InvalidArgument(format!(
            "PR #{} is {:?}, not Open",
            pr.number, pr.state
        )));
    }

    validate_branch_name(&pr.base_branch, "base")?;
    validate_branch_name(&pr.head_branch, "head")?;

    let head_ref = format!("refs/heads/{}", pr.head_branch);
    let head_oid = repo.rev_parse_opt(&head_ref).ok_or_else(|| {
        AghError::InvalidArgument(format!("head branch '{}' not found", pr.head_branch))
    })?;

    if !args.skip_verify {
        let replay = agh_verify::replay::replay_pair(repo, &pr.base_branch, &pr.head_branch)?;
        if !replay.clean {
            let files = if replay.conflicted_files.is_empty() {
                "unknown files".to_string()
            } else {
                replay.conflicted_files.join(", ")
            };
            return Err(AghError::VerificationFailed(format!(
                "PR #{} conflicts with '{}': {files}",
                pr.number, pr.base_branch
            )));
        }

        if repo
            .rev_parse_opt(agh_verify::harness::VERIFY_SUITE_REF)
            .is_some()
        {
            let gate =
                agh_verify::harness::run_cleanroom_gate(repo, &pr.base_branch, &pr.head_branch)?;
            if !gate.passed {
                let failed_commands: Vec<&str> = gate
                    .command_results
                    .iter()
                    .filter(|r| !r.passed)
                    .map(|r| r.name.as_str())
                    .collect();
                let failed_list = if failed_commands.is_empty() {
                    "none".to_string()
                } else {
                    failed_commands.join(", ")
                };
                return Err(AghError::VerificationFailed(format!(
                    "PR #{} failed clean-room verification gate (failed_commands: [{failed_list}]): {}",
                    pr.number,
                    gate.redacted_summary.trim()
                )));
            }
        }
    }

    // Ensure the main repository checkout is on `base_branch`.
    let current_branch = repo.run(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current_branch.trim() != pr.base_branch {
        repo.run(&["checkout", &pr.base_branch])?;
    }

    let strategy = if args.squash {
        "squash"
    } else if args.rebase {
        "rebase"
    } else {
        "merge"
    };

    match strategy {
        "squash" => {
            repo.run(&["merge", "--squash", &pr.head_branch])?;
            let msg = format!("{} (#{})", pr.title, pr.number);
            repo.run(&["commit", "-m", &msg])?;
        }
        "rebase" => {
            let merge_base = repo
                .run(&["merge-base", &pr.base_branch, &pr.head_branch])?
                .trim()
                .to_string();
            let range = format!("{merge_base}..{head_oid}");
            repo.run(&["cherry-pick", &range])?;
        }
        _ => {
            let msg = format!("Merge PR #{}: {}", pr.number, pr.title);
            repo.run(&["merge", "--no-ff", &pr.head_branch, "-m", &msg])?;
        }
    }

    let new_base_oid = repo.rev_parse_opt(&format!("refs/heads/{}", pr.base_branch));
    let wt_manager = WorktreeManager::new(repo.clone());
    wt_manager.cleanup_worktree(&pr.head_branch, args.delete_branch)?;

    pr.state = PrState::Merged;
    pr.base_oid = new_base_oid;
    pr.head_oid = Some(head_oid);
    pr.worktree_path = None;
    pr.updated_at = now_unix_secs();

    save_pr(repo, &pr, &format!("pr merge #{} ({strategy})", pr.number))?;
    Ok(format!(
        "Merged PR #{} into {} via {strategy}",
        pr.number, pr.base_branch
    ))
}

fn handle_close(repo: &GitRepo, args: &PrCloseArgs) -> Result<String> {
    let mut pr = load_pr(repo, args.number)?;
    if pr.state != PrState::Open {
        return Err(AghError::InvalidArgument(format!(
            "PR #{} is {:?}, not Open",
            pr.number, pr.state
        )));
    }

    validate_branch_name(&pr.head_branch, "head")?;
    let wt_manager = WorktreeManager::new(repo.clone());
    wt_manager.cleanup_worktree(&pr.head_branch, args.delete_branch)?;

    pr.state = PrState::Closed;
    pr.worktree_path = None;
    pr.updated_at = now_unix_secs();

    save_pr(repo, &pr, &format!("pr close #{}", pr.number))?;
    Ok(format!("Closed PR #{}", pr.number))
}

/// Load a single Pull Request from `refs/agh/prs/<number>`.
pub fn load_pr(repo: &GitRepo, number: u64) -> Result<PullRequest> {
    let ref_name = format!("{PRS_REF_PREFIX}{number}");
    let oid = repo
        .rev_parse_opt(&ref_name)
        .ok_or_else(|| AghError::NotFound {
            kind: "pull_request".to_string(),
            id: number.to_string(),
        })?;
    read_pr_at_oid(repo, &oid)
}

/// List all Pull Requests stored under `refs/agh/prs/*` sorted by number ascending.
pub fn list_all_prs(repo: &GitRepo) -> Result<Vec<PullRequest>> {
    let refs = repo.list_refs(PRS_REF_PREFIX)?;
    let mut prs = Vec::new();
    for (ref_name, oid) in refs {
        let Some(suffix) = ref_name.strip_prefix(PRS_REF_PREFIX) else {
            continue;
        };
        if suffix.parse::<u64>().is_err() {
            continue;
        }
        prs.push(read_pr_at_oid(repo, &oid)?);
    }
    prs.sort_by_key(|p| p.number);
    Ok(prs)
}

fn read_pr_at_oid(repo: &GitRepo, oid: &str) -> Result<PullRequest> {
    let bytes = match repo.cat_file(&format!("{oid}:state.json")) {
        Ok(b) => b,
        Err(_) => repo.cat_file(&format!("{oid}:event.json"))?,
    };
    Ok(serde_json::from_slice(&bytes)?)
}

fn save_pr(repo: &GitRepo, pr: &PullRequest, message: &str) -> Result<String> {
    let ref_name = format!("{PRS_REF_PREFIX}{}", pr.number);
    let prev_oid = repo.rev_parse_opt(&ref_name);
    let payload = serde_json::to_vec_pretty(pr)?;
    let blob_oid = repo.write_blob(&payload)?;
    let tree_oid = repo.write_single_file_tree("state.json", &blob_oid)?;
    let commit_oid = repo.commit_tree(&tree_oid, prev_oid.as_deref(), message)?;
    repo.update_ref(&ref_name, &commit_oid, prev_oid.as_deref())?;
    Ok(commit_oid)
}

fn next_pr_number(repo: &GitRepo) -> Result<u64> {
    let refs = repo.list_refs(PRS_REF_PREFIX)?;
    let max_num = refs
        .iter()
        .filter_map(|(r, _)| r.strip_prefix(PRS_REF_PREFIX)?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    max_num
        .checked_add(1)
        .ok_or_else(|| AghError::Storage("PR sequence overflow".to_string()))
}

fn resolve_or_spawn_worktree(
    wt_manager: &WorktreeManager,
    repo: &GitRepo,
    head: &str,
    base: &str,
) -> Result<Option<std::path::PathBuf>> {
    // If already checked out in a managed worktree, reuse it.
    if let Some(existing) = wt_manager
        .list_worktrees()?
        .into_iter()
        .find(|w| w.branch == head)
    {
        return Ok(Some(existing.path));
    }

    // If the branch is checked out in the main repo root, do not spawn a duplicate worktree.
    let current = repo
        .run(&["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_default();
    if current.trim() == head {
        return Ok(None);
    }

    // Otherwise spawn an isolated worktree under `.git/agh/worktrees/<sanitized_branch>`.
    let info = wt_manager.spawn_worktree(head, base)?;
    Ok(Some(info.path))
}

fn parse_pr_state_filter(raw: &str) -> Result<Option<PrState>> {
    match raw.to_ascii_lowercase().as_str() {
        "open" => Ok(Some(PrState::Open)),
        "merged" => Ok(Some(PrState::Merged)),
        "closed" => Ok(Some(PrState::Closed)),
        "all" => Ok(None),
        other => Err(AghError::InvalidArgument(format!(
            "invalid PR state filter '{other}' (expected open, merged, closed, or all)"
        ))),
    }
}

fn resolve_git_author(repo: &GitRepo) -> String {
    repo.run(&["config", "user.name"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "agent".to_string())
}

fn validate_branch_name(name: &str, field: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(AghError::InvalidArgument(format!(
            "{field} branch name must not be empty"
        )));
    }
    if name.starts_with('-') {
        return Err(AghError::InvalidArgument(format!(
            "{field} branch name must not start with '-': {name}"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(AghError::InvalidArgument(format!(
            "{field} branch name must not contain control characters"
        )));
    }
    Ok(())
}

fn dispatch_auto_hooks<K, V, I>(
    repo: &GitRepo,
    event: HookEvent,
    entity_id: &str,
    env_vars: I,
) -> Result<()>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let outcome = HookEngine::load_from_repo(repo)?.dispatch(event, entity_id, env_vars)?;
    match outcome {
        HookOutcome::NoHooks => Ok(()),
        HookOutcome::EscalatedToHuman {
            entity_id,
            rounds,
            max_rounds,
        } => Err(AghError::VerificationFailed(format!(
            "hook circuit breaker tripped for '{}' on '{}' (round {} > max_rounds {}): escalated to human",
            event.as_str(),
            entity_id,
            rounds,
            max_rounds
        ))),
        HookOutcome::Executed { results, .. } => {
            for res in results {
                if let HookRunResult::Sync(sync_res) = res
                    && !sync_res.success
                {
                    return Err(AghError::VerificationFailed(format!(
                        "sync hook failed (exit {:?}): {}",
                        sync_res.exit_code,
                        sync_res.stderr.trim()
                    )));
                }
            }
            Ok(())
        }
    }
}
