//! Phase 4 reasoning context (`agh context`) and local event hook (`agh hooks`) CLI commands.

use agh_core::context::{ContextResolution, ContextStore, RetrievedContext};
use agh_core::hooks::{HookEngine, HookEvent, HookOutcome, HookRunResult};
use agh_core::{AghError, GitRepo, Result};
use clap::{Args, Subcommand, ValueEnum};

/// Arguments for `agh context ...`.
#[derive(Debug, Args)]
pub struct ContextArgs {
    #[command(subcommand)]
    pub command: ContextCommand,
}

/// Subcommands under `agh context`.
#[derive(Debug, Subcommand)]
pub enum ContextCommand {
    /// Record a new 3-tier reasoning context checkpoint anchored to `HEAD`.
    Checkpoint(ContextCheckpointArgs),
    /// List recorded reasoning context checkpoints for a branch.
    List(ContextListArgs),
    /// Retrieve a specific abstraction tier from a branch's context chain.
    Retrieve(ContextRetrieveArgs),
}

#[derive(Debug, Args)]
pub struct ContextCheckpointArgs {
    /// Target Git branch for the context chain (`refs/agh/context/<branch>`).
    #[arg(long)]
    pub branch: String,
    /// Tier 1: High-level goal and architectural roadmap.
    #[arg(long)]
    pub roadmap: String,
    /// Tier 2: Milestone commit summary and key decisions.
    #[arg(long)]
    pub summary: String,
    /// Tier 3: Optional fine-grained Observation-Thought-Action (OTA) execution trace.
    #[arg(long, default_value = "")]
    pub trace: String,
    /// Optional linked local PR snapshot number.
    #[arg(long)]
    pub pr: Option<u64>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ContextListArgs {
    /// Target Git branch whose context checkpoints will be listed.
    pub branch: String,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// CLI abstraction tier selector for `agh context retrieve`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ContextTierArg {
    Roadmap,
    #[default]
    Summary,
    Trace,
}

impl From<ContextTierArg> for ContextResolution {
    fn from(tier: ContextTierArg) -> Self {
        match tier {
            ContextTierArg::Roadmap => ContextResolution::Roadmap,
            ContextTierArg::Summary => ContextResolution::Summary,
            ContextTierArg::Trace => ContextResolution::Trace,
        }
    }
}

#[derive(Debug, Args)]
pub struct ContextRetrieveArgs {
    /// Target Git branch whose context will be retrieved.
    pub branch: String,
    /// Optional specific checkpoint ID (defaults to latest checkpoint on the branch).
    #[arg(long)]
    pub checkpoint: Option<String>,
    /// Context abstraction tier (`roadmap`, `summary`, or `trace`).
    #[arg(long, value_enum, default_value_t = ContextTierArg::Summary)]
    pub tier: ContextTierArg,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `agh hooks ...`.
#[derive(Debug, Args)]
pub struct HooksArgs {
    #[command(subcommand)]
    pub command: HooksCommand,
}

/// Subcommands under `agh hooks`.
#[derive(Debug, Subcommand)]
pub enum HooksCommand {
    /// Dispatch a local lifecycle hook event from `.git/agh/hooks.toml`.
    Run(HooksRunArgs),
}

#[derive(Debug, Args)]
pub struct HooksRunArgs {
    /// Lifecycle event name (`on_issue_created`, `on_pr_opened`, `on_pr_updated`,
    /// `on_review_requested`, `on_review_submitted`, `on_pr_merged`).
    pub event: String,
    /// Entity identifier (e.g., `pr-1`, `issue-42`) for round-count tracking.
    #[arg(long)]
    pub entity: String,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Execute `agh context <subcommand>`.
pub fn run_context(repo: &GitRepo, args: &ContextArgs) -> Result<String> {
    let store = ContextStore::new(repo.clone());
    match &args.command {
        ContextCommand::Checkpoint(cp_args) => {
            let checkpoint_id = store.checkpoint(
                &cp_args.branch,
                &cp_args.roadmap,
                &cp_args.summary,
                &cp_args.trace,
                cp_args.pr,
            )?;
            if cp_args.json {
                let payload = serde_json::json!({
                    "checkpoint_id": checkpoint_id,
                    "branch": cp_args.branch,
                    "pr_snapshot": cp_args.pr,
                });
                Ok(serde_json::to_string_pretty(&payload)?)
            } else {
                Ok(format!(
                    "Recorded context checkpoint '{}' on branch '{}'",
                    checkpoint_id, cp_args.branch
                ))
            }
        }
        ContextCommand::List(list_args) => {
            let checkpoints = store.list_checkpoints(&list_args.branch)?;
            if list_args.json {
                Ok(serde_json::to_string_pretty(&checkpoints)?)
            } else if checkpoints.is_empty() {
                Ok(format!(
                    "No context checkpoints found for branch '{}'.",
                    list_args.branch
                ))
            } else {
                let mut lines = Vec::with_capacity(checkpoints.len());
                for cp in &checkpoints {
                    let short_oid: String = cp.commit_oid.chars().take(8).collect();
                    lines.push(format!(
                        "{}\t{}\t{}\t{}",
                        cp.id, short_oid, cp.created_at, cp.commit_summary
                    ));
                }
                Ok(lines.join("\n"))
            }
        }
        ContextCommand::Retrieve(ret_args) => {
            let resolution: ContextResolution = ret_args.tier.into();
            let retrieved = match &ret_args.checkpoint {
                None => store.retrieve(&ret_args.branch, resolution)?,
                Some(cp_id) => {
                    let target_id = cp_id.trim();
                    let checkpoints = store.list_checkpoints(&ret_args.branch)?;
                    let cp = checkpoints
                        .into_iter()
                        .find(|c| c.id == target_id)
                        .ok_or_else(|| AghError::NotFound {
                            kind: "checkpoint".to_string(),
                            id: target_id.to_string(),
                        })?;
                    let content = match resolution {
                        ContextResolution::Roadmap => cp.roadmap,
                        ContextResolution::Summary => cp.commit_summary,
                        ContextResolution::Trace => cp.ota_trace,
                    };
                    RetrievedContext {
                        checkpoint_id: cp.id,
                        branch: cp.branch,
                        commit_oid: cp.commit_oid,
                        resolution,
                        content,
                        pr_snapshot: cp.pr_snapshot,
                        created_at: cp.created_at,
                    }
                }
            };
            if ret_args.json {
                Ok(serde_json::to_string_pretty(&retrieved)?)
            } else {
                Ok(format!(
                    "Checkpoint: {} (branch: {}, tier: {:?})\n{}",
                    retrieved.checkpoint_id,
                    retrieved.branch,
                    retrieved.resolution,
                    retrieved.content
                ))
            }
        }
    }
}

/// Execute `agh hooks <subcommand>`.
pub fn run_hooks(repo: &GitRepo, args: &HooksArgs) -> Result<String> {
    match &args.command {
        HooksCommand::Run(run_args) => {
            let engine = HookEngine::load_from_repo(repo)?;
            let outcome = match parse_hook_event(&run_args.event)? {
                Some(event) => {
                    engine.dispatch(event, &run_args.entity, std::iter::empty::<(&str, &str)>())?
                }
                None => HookOutcome::NoHooks,
            };
            if run_args.json {
                Ok(serde_json::to_string_pretty(&outcome)?)
            } else {
                Ok(format_hook_outcome(
                    &run_args.event,
                    &run_args.entity,
                    &outcome,
                ))
            }
        }
    }
}

fn parse_hook_event(raw: &str) -> Result<Option<HookEvent>> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on_issue_created" => Ok(Some(HookEvent::OnIssueCreated)),
        "on_pr_opened" => Ok(Some(HookEvent::OnPrOpened)),
        "on_pr_updated" => Ok(Some(HookEvent::OnPrUpdated)),
        "on_review_submitted" => Ok(Some(HookEvent::OnReviewSubmitted)),
        // Valid lifecycle events not yet backed by a dedicated hooks.toml table return NoHooks.
        "on_review_requested" | "on_pr_merged" => Ok(None),
        other => Err(AghError::InvalidArgument(format!(
            "unknown hook event '{other}' (expected one of: on_issue_created, on_pr_opened, on_pr_updated, on_review_requested, on_review_submitted, on_pr_merged)"
        ))),
    }
}

fn format_hook_outcome(event: &str, entity: &str, outcome: &HookOutcome) -> String {
    match outcome {
        HookOutcome::NoHooks => {
            format!("No hooks configured for event '{event}' (entity: {entity}).")
        }
        HookOutcome::Executed {
            entity_id,
            round,
            max_rounds,
            results,
        } => {
            let mut out = format!(
                "Executed {} hook(s) for '{}' on '{}' (round {}/{})",
                results.len(),
                event,
                entity_id,
                round,
                max_rounds
            );
            for res in results {
                match res {
                    HookRunResult::Sync(sync_res) => {
                        let name = sync_res.hook_name.as_deref().unwrap_or(&sync_res.command);
                        let status = if sync_res.success { "ok" } else { "failed" };
                        out.push_str(&format!("\n  [sync] {name}: {status}"));
                    }
                    HookRunResult::Async(async_res) => {
                        let name = async_res.hook_name.as_deref().unwrap_or(&async_res.command);
                        out.push_str(&format!("\n  [async] {name}: pid={}", async_res.pid));
                    }
                }
            }
            out
        }
        HookOutcome::EscalatedToHuman {
            entity_id,
            rounds,
            max_rounds,
        } => {
            format!(
                "Hook circuit breaker triggered for '{event}' on '{entity_id}' (round {rounds} > max_rounds {max_rounds}): escalated to human."
            )
        }
    }
}
