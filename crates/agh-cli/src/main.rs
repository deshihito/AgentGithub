pub mod cmd_context;
pub mod cmd_issue;
pub mod cmd_pr;
pub mod cmd_promote;
pub mod cmd_setup;
pub mod cmd_verify;

use agh_core::context::ContextStore;
use agh_core::index::DerivedIndex;
use agh_core::{AghError, GitRepo, Result};
use agh_mcp::server::{AgentPhase, McpServer};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

/// AgentGithub (`agh`): Local-first Git-native forge for AI coding agents.
#[derive(Debug, Parser)]
#[command(
    name = "agh",
    version,
    about = "AgentGithub: Local-first Git-native forge for AI coding agents"
)]
pub struct Cli {
    /// Optional path inside a Git repository (defaults to current working directory).
    #[arg(long = "repo-path", global = true)]
    pub repo_path: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Print workspace health, version, and local forge summary.
    Status,
    /// Initialize `.git/agh/config.toml` and internal metadata ref without polluting the working tree.
    Init(cmd_issue::InitArgs),
    /// Generate ready-to-paste MCP client configuration snippets or a `.git/agh/hooks.toml` template.
    Setup(cmd_setup::SetupArgs),
    /// Manage local Git-native Issues (`gh issue`-compatible).
    Issue(cmd_issue::IssueArgs),
    /// Manage local Pull Requests with worktree isolation (`gh pr`-compatible).
    Pr(PrArgs),
    /// Synchronize upstream GitHub Issues into local `refs/agh/issues/*`.
    Sync(cmd_promote::SyncArgs),
    /// Promote a local multi-commit PR to upstream GitHub as a single squashed commit.
    Promote(cmd_promote::PromoteArgs),
    /// Run the phase-scoped Model Context Protocol (MCP) server.
    Mcp(McpArgs),
    /// Inspect and repair the derived `redb` index cache from `refs/agh/*`.
    Doctor(DoctorArgs),
    /// Atomically rewind both Git branch HEAD and 3-tier reasoning context to a checkpoint.
    Rewind(RewindArgs),
    /// Run headless merge replay, clean-room verification gates, and contract collision checks.
    Verify(cmd_verify::VerifyArgs),
    /// Plan parallel/sequential PR execution waves from historical lineage conflict risk.
    PlanQueue(cmd_verify::PlanQueueArgs),
    /// Export 3-way conflict and verification lineage records (`refs/agh/lineage/*`).
    Lineage(cmd_verify::LineageArgs),
    /// Manage 3-tier GCC reasoning context checkpoints (`refs/agh/context/*`).
    Context(cmd_context::ContextArgs),
    /// Dispatch local lifecycle hooks configured in `.git/agh/hooks.toml`.
    Hooks(cmd_context::HooksArgs),
}

#[derive(Debug, Args)]
pub struct PrArgs {
    #[command(subcommand)]
    pub command: cmd_pr::PrCommand,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub command: McpCommand,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Start the newline-delimited JSON-RPC 2.0 MCP server over stdio.
    Serve(McpServeArgs),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum McpRole {
    Triage,
    Coding,
    Review,
    #[default]
    All,
}

impl From<McpRole> for AgentPhase {
    fn from(role: McpRole) -> Self {
        match role {
            McpRole::Triage => AgentPhase::Triage,
            McpRole::Coding => AgentPhase::Coding,
            McpRole::Review => AgentPhase::Review,
            McpRole::All => AgentPhase::All,
        }
    }
}

#[derive(Debug, Args)]
pub struct McpServeArgs {
    /// Agent execution phase controlling exposed MCP primitives (`<= 1,500` tokens).
    #[arg(long, value_enum, default_value_t = McpRole::All)]
    pub role: McpRole,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Drop and deterministically rebuild `.git/agh/cache.redb` from `refs/agh/*`.
    #[arg(long, default_value_t = false)]
    pub rebuild_index: bool,
}

#[derive(Debug, Args)]
pub struct RewindArgs {
    /// Target Git branch whose HEAD and context chain will be rewound.
    pub branch: String,
    /// Checkpoint ID recorded under `refs/agh/context/<branch>`.
    pub checkpoint_id: String,
}

fn discover_repo(repo_path: Option<&PathBuf>) -> Result<GitRepo> {
    let start = match repo_path {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    GitRepo::discover(start)
}

fn run(cli: Cli) -> Result<Option<String>> {
    match cli.command {
        Commands::Status => {
            let mut out = format!("AgentGithub v{}", env!("CARGO_PKG_VERSION"));
            if let Ok(repo) = discover_repo(cli.repo_path.as_ref()) {
                let initialized = repo.agh_dir().join("config.toml").exists();
                let issues = cmd_issue::list_all_issues(&repo)
                    .map(|v| v.len())
                    .unwrap_or(0);
                let prs = cmd_pr::list_all_prs(&repo).map(|v| v.len()).unwrap_or(0);
                out.push_str(&format!(
                    "\nRepository: {}\nInitialized: {}\nLocal issues: {}\nLocal PRs: {}",
                    repo.root().display(),
                    initialized,
                    issues,
                    prs
                ));
            } else {
                out.push_str(" (not inside a Git repository)");
            }
            Ok(Some(out))
        }
        Commands::Init(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_issue::run_init_with_args(&repo, &args)?;
            Ok(Some(msg))
        }
        Commands::Setup(args) => {
            let msg = cmd_setup::run_setup(&args)?;
            Ok(Some(msg))
        }
        Commands::Issue(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_issue::run_issue(&repo, &args.command)?;
            Ok(Some(msg))
        }
        Commands::Pr(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_pr::execute(&repo, &args.command)?;
            Ok(Some(msg))
        }
        Commands::Sync(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            match args.target {
                cmd_promote::SyncTarget::Issues {
                    state,
                    repo: gh_repo,
                } => {
                    let bridge = match gh_repo {
                        Some(r) => cmd_promote::SystemGhBridge::with_repo(r),
                        None => cmd_promote::SystemGhBridge::new(),
                    }
                    .with_cwd(repo.root());
                    let report = cmd_promote::sync_upstream_issues(&repo, &bridge, state)?;
                    Ok(Some(format!(
                        "Synced upstream issues: fetched={}, created={}, updated={}, unchanged={}",
                        report.fetched,
                        report.created.len(),
                        report.updated.len(),
                        report.unchanged.len()
                    )))
                }
            }
        }
        Commands::Promote(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let bridge = match args.repo {
                Some(r) => cmd_promote::SystemGhBridge::with_repo(r),
                None => cmd_promote::SystemGhBridge::new(),
            }
            .with_cwd(repo.root());
            let mut opts = cmd_promote::PromoteOptions::new(args.pr_number);
            opts.remote = args.remote;
            opts.promotion_branch = args.branch;
            opts.base_branch = args.base;
            opts.title = args.title;
            opts.draft = args.draft;
            opts.dry_run = args.dry_run;
            let result = cmd_promote::promote_local_pr(&repo, &bridge, opts)?;
            if result.plan.dry_run {
                Ok(Some(cmd_promote::format_promotion_plan_preview(
                    &result.plan,
                )))
            } else {
                let url = result
                    .upstream_pr
                    .as_ref()
                    .map(|p| p.url.as_str())
                    .unwrap_or("(no URL returned)");
                Ok(Some(format!(
                    "Promoted local PR #{} via branch '{}' -> {}",
                    result.plan.local_pr_number, result.plan.promotion_branch, url
                )))
            }
        }
        Commands::Mcp(args) => match args.command {
            McpCommand::Serve(serve_args) => {
                let repo = discover_repo(cli.repo_path.as_ref())?;
                let mut server = McpServer::new(repo, serve_args.role.into());
                let stdin = io::stdin();
                let stdout = io::stdout();
                server
                    .serve_stdio(stdin.lock(), stdout.lock())
                    .map_err(AghError::Io)?;
                Ok(None)
            }
        },
        Commands::Doctor(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let index = DerivedIndex::open(&repo)?;
            let stats = if args.rebuild_index {
                index.rebuild(&repo)?
            } else {
                index.sync_incremental(&repo)?
            };
            let mode = if args.rebuild_index {
                "rebuild"
            } else {
                "incremental sync"
            };
            Ok(Some(format!(
                "Index {} complete ({}): issues_updated={}, prs_updated={}, refs_skipped={}, refs_pruned={}",
                mode,
                index.path().display(),
                stats.issues_updated,
                stats.prs_updated,
                stats.refs_skipped,
                stats.refs_pruned
            )))
        }
        Commands::Rewind(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let store = ContextStore::new(repo);
            let outcome = store.rewind(&args.branch, &args.checkpoint_id)?;
            Ok(Some(format!(
                "Rewound branch '{}' to checkpoint '{}' (restored HEAD: {}, context commit: {})",
                args.branch,
                outcome.checkpoint.id,
                outcome.restored_head_oid,
                outcome.context_commit_oid
            )))
        }
        Commands::Verify(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_verify::run_verify(&repo, &args)?;
            Ok(Some(msg))
        }
        Commands::PlanQueue(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_verify::run_plan_queue(&repo, &args)?;
            Ok(Some(msg))
        }
        Commands::Lineage(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_verify::run_lineage(&repo, &args)?;
            Ok(Some(msg))
        }
        Commands::Context(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_context::run_context(&repo, &args)?;
            Ok(Some(msg))
        }
        Commands::Hooks(args) => {
            let repo = discover_repo(cli.repo_path.as_ref())?;
            let msg = cmd_context::run_hooks(&repo, &args)?;
            Ok(Some(msg))
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(Some(output)) => {
            if !output.is_empty() {
                println!("{output}");
            }
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
