//! Phase 3-4 verification, merge replay, contract collision, queue planning, and lineage CLI commands.

use crate::cmd_pr;
use agh_core::git_exec::validate_git_ref_arg;
use agh_core::types::PrState;
use agh_core::{AghError, GitRepo, Result};
use agh_verify::contracts::{ContractCollision, detect_contract_collisions};
use agh_verify::harness::{
    ActorRole, GateReport, OverlayFile, VerifyCommand, VerifySuiteConfig, register_suite,
    run_cleanroom_gate,
};
use agh_verify::lineage::{
    CandidateTask, ConflictRiskPredictor, LineageStore, format_execution_plan, plan_execution_queue,
};
use agh_verify::replay::{BatchReplayReport, PairReplayReport, replay_all_active_prs, replay_pair};
use clap::{Args, Subcommand};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

/// Arguments for `agh verify ...`.
#[derive(Debug, Args)]
pub struct VerifyArgs {
    #[command(subcommand)]
    pub command: VerifyCommandArg,
}

/// Subcommands under `agh verify`.
#[derive(Debug, Subcommand)]
pub enum VerifyCommandArg {
    /// Run a headless 3-way speculative merge replay between two Git refs.
    Replay(VerifyReplayArgs),
    /// Replay all open local PRs against a base branch and against each other.
    ReplayAll(VerifyReplayAllArgs),
    /// Execute the immutable clean-room verification gate for a head ref against a base ref.
    Gate(VerifyGateArgs),
    /// Register or update the immutable clean-room verification suite (`refs/agh/verify/suite`).
    RegisterSuite(VerifyRegisterSuiteArgs),
    /// Detect cross-branch Layer 2 public contract collisions between two branches against a base ref.
    Contracts(VerifyContractsArgs),
}

#[derive(Debug, Args)]
pub struct VerifyReplayArgs {
    /// First Git ref or commit to merge-replay.
    pub head_a: String,
    /// Second Git ref or commit to merge-replay.
    pub head_b: String,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct VerifyReplayAllArgs {
    /// Base branch to replay every open PR against.
    #[arg(long, default_value = "main")]
    pub base: String,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct VerifyGateArgs {
    /// Candidate head ref to test inside the clean-room harness.
    pub head_ref: String,
    /// Target integration base ref.
    #[arg(long, default_value = "main")]
    pub base: String,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct VerifyRegisterSuiteArgs {
    /// Name of the verification command in the suite.
    #[arg(long)]
    pub name: String,
    /// Shell command executed inside the clean-room directory.
    #[arg(long = "cmd")]
    pub cmd: String,
    /// Per-command timeout in seconds (`0` disables timeout).
    #[arg(long, default_value_t = 120)]
    pub timeout: u64,
    /// Optional overlay file mapping in `<rel_path>=<local_file>` format (repeatable).
    #[arg(long = "overlay")]
    pub overlays: Vec<String>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct VerifyContractsArgs {
    /// Common base ref to diff both branches against.
    pub base_ref: String,
    /// First candidate branch/ref.
    pub branch_a: String,
    /// Second candidate branch/ref.
    pub branch_b: String,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `agh plan-queue`.
#[derive(Debug, Args)]
pub struct PlanQueueArgs {
    /// Base branch used to compute changed files for each open PR.
    #[arg(long, default_value = "main")]
    pub base: String,
    /// Conflict risk threshold (`0.0..=1.0`) above which PRs are serialized into separate waves.
    #[arg(long, default_value_t = 0.5)]
    pub threshold: f64,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `agh lineage ...`.
#[derive(Debug, Args)]
pub struct LineageArgs {
    #[command(subcommand)]
    pub command: LineageCommand,
}

/// Subcommands under `agh lineage`.
#[derive(Debug, Subcommand)]
pub enum LineageCommand {
    /// Export all stored lineage records (`refs/agh/lineage/*`) as newline-delimited JSON (JSONL).
    Export,
}

/// Execute `agh verify <subcommand>`.
pub fn run_verify(repo: &GitRepo, args: &VerifyArgs) -> Result<String> {
    match &args.command {
        VerifyCommandArg::Replay(replay_args) => {
            let report = replay_pair(repo, &replay_args.head_a, &replay_args.head_b)?;
            if replay_args.json {
                Ok(serde_json::to_string_pretty(&report)?)
            } else {
                Ok(format_pair_replay(&report))
            }
        }
        VerifyCommandArg::ReplayAll(replay_all_args) => {
            let prs = cmd_pr::list_all_prs(repo)?;
            let branches: Vec<(u64, String)> = prs
                .into_iter()
                .filter(|pr| pr.state == PrState::Open)
                .map(|pr| (pr.number, pr.head_branch))
                .collect();
            let report = replay_all_active_prs(repo, &replay_all_args.base, &branches)?;
            if replay_all_args.json {
                Ok(serde_json::to_string_pretty(&report)?)
            } else {
                Ok(format_batch_replay(&report))
            }
        }
        VerifyCommandArg::Gate(gate_args) => {
            let report = run_cleanroom_gate(repo, &gate_args.base, &gate_args.head_ref)?;
            let formatted = if gate_args.json {
                serde_json::to_string_pretty(&report)?
            } else {
                format_gate_report(&report)
            };
            if report.passed {
                Ok(formatted)
            } else {
                println!("{formatted}");
                Err(AghError::VerificationFailed(format!(
                    "clean-room verification gate failed for '{}' against '{}'",
                    gate_args.head_ref, gate_args.base
                )))
            }
        }
        VerifyCommandArg::RegisterSuite(reg_args) => {
            let overlays = load_overlay_files(&reg_args.overlays)?;
            let config = VerifySuiteConfig {
                commands: vec![VerifyCommand::new(&reg_args.name, &reg_args.cmd)],
                timeout_secs: reg_args.timeout,
                overlay_files: Vec::new(),
            };
            let commit_oid = register_suite(repo, ActorRole::Admin, &config, &overlays)?;
            if reg_args.json {
                let payload = serde_json::json!({
                    "suite_commit_oid": commit_oid,
                    "command_name": reg_args.name,
                    "timeout_secs": reg_args.timeout,
                    "overlay_count": overlays.len(),
                });
                Ok(serde_json::to_string_pretty(&payload)?)
            } else {
                Ok(format!(
                    "Registered verification suite '{}' (commit: {}, timeout: {}s, overlays: {})",
                    reg_args.name,
                    commit_oid,
                    reg_args.timeout,
                    overlays.len()
                ))
            }
        }
        VerifyCommandArg::Contracts(contract_args) => {
            let collisions = run_contracts_check(
                repo,
                &contract_args.base_ref,
                &contract_args.branch_a,
                &contract_args.branch_b,
            )?;
            if contract_args.json {
                Ok(serde_json::to_string_pretty(&collisions)?)
            } else {
                Ok(format_contract_collisions(
                    &contract_args.base_ref,
                    &contract_args.branch_a,
                    &contract_args.branch_b,
                    &collisions,
                ))
            }
        }
    }
}

/// Execute `agh plan-queue`.
pub fn run_plan_queue(repo: &GitRepo, args: &PlanQueueArgs) -> Result<String> {
    validate_git_ref_arg(&args.base)?;
    let prs = cmd_pr::list_all_prs(repo)?;
    let open_prs: Vec<_> = prs
        .into_iter()
        .filter(|pr| pr.state == PrState::Open)
        .collect();

    let mut candidates = Vec::with_capacity(open_prs.len());
    for pr in open_prs {
        let changed_files = diff_changed_files(repo, &args.base, &pr.head_branch)?;
        candidates.push(CandidateTask {
            id: format!("pr-{}", pr.number),
            title: pr.title,
            target_files: changed_files,
            lineage_files: Vec::new(),
            priority: 0,
        });
    }

    let records = LineageStore::new(repo).list()?;
    let predictor = ConflictRiskPredictor::from_records(&records);
    let plan = plan_execution_queue(&candidates, &predictor, args.threshold);

    if args.json {
        Ok(serde_json::to_string_pretty(&plan)?)
    } else {
        Ok(format_execution_plan(&plan).trim_end().to_string())
    }
}

/// Execute `agh lineage <subcommand>`.
pub fn run_lineage(repo: &GitRepo, args: &LineageArgs) -> Result<String> {
    match args.command {
        LineageCommand::Export => {
            let jsonl = LineageStore::new(repo).export_jsonl()?;
            Ok(jsonl.trim_end_matches('\n').to_string())
        }
    }
}

fn load_overlay_files(specs: &[String]) -> Result<Vec<OverlayFile>> {
    let mut overlays = Vec::with_capacity(specs.len());
    for spec in specs {
        let Some((rel_path, local_file)) = spec.split_once('=') else {
            return Err(AghError::InvalidArgument(format!(
                "invalid --overlay '{spec}': expected <rel_path>=<local_file>"
            )));
        };
        let rel_trimmed = rel_path.trim();
        let local_trimmed = local_file.trim();
        if rel_trimmed.is_empty() || local_trimmed.is_empty() {
            return Err(AghError::InvalidArgument(format!(
                "invalid --overlay '{spec}': both rel_path and local_file must be non-empty"
            )));
        }
        let bytes = fs::read(local_trimmed)?;
        overlays.push((rel_trimmed.to_string(), bytes));
    }
    Ok(overlays)
}

fn diff_changed_files(repo: &GitRepo, base_ref: &str, head_ref: &str) -> Result<Vec<String>> {
    validate_git_ref_arg(base_ref)?;
    validate_git_ref_arg(head_ref)?;
    let range = format!("{base_ref}...{head_ref}");
    let out = match repo.run(&["diff", "--name-only", &range]) {
        Ok(output) => output,
        Err(_) => repo.run(&["diff", "--name-only", base_ref, head_ref])?,
    };
    let mut files: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

fn run_contracts_check(
    repo: &GitRepo,
    base_ref: &str,
    branch_a: &str,
    branch_b: &str,
) -> Result<Vec<ContractCollision>> {
    let changed_a = diff_changed_files(repo, base_ref, branch_a)?;
    let changed_b = diff_changed_files(repo, base_ref, branch_b)?;

    let mut all_paths = BTreeSet::new();
    for path in changed_a.into_iter().chain(changed_b) {
        all_paths.insert(path);
    }

    let mut base_files = BTreeMap::new();
    let mut branch_a_files = BTreeMap::new();
    let mut branch_b_files = BTreeMap::new();

    for path in &all_paths {
        if let Some(content) = read_rev_file_utf8(repo, base_ref, path) {
            base_files.insert(path.clone(), content);
        }
        if let Some(content) = read_rev_file_utf8(repo, branch_a, path) {
            branch_a_files.insert(path.clone(), content);
        }
        if let Some(content) = read_rev_file_utf8(repo, branch_b, path) {
            branch_b_files.insert(path.clone(), content);
        }
    }

    Ok(detect_contract_collisions(
        &base_files,
        &branch_a_files,
        &branch_b_files,
    ))
}

fn read_rev_file_utf8(repo: &GitRepo, rev: &str, path: &str) -> Option<String> {
    let spec = format!("{rev}:{path}");
    let bytes = repo.cat_file(&spec).ok()?;
    String::from_utf8(bytes).ok()
}

fn format_pair_replay(report: &PairReplayReport) -> String {
    let status = if report.clean { "CLEAN" } else { "CONFLICT" };
    let mut out = format!(
        "Replay {} x {}: {} ({}ms)",
        report.head_a, report.head_b, status, report.elapsed_ms
    );
    if let Some(tree) = &report.merged_tree_oid {
        out.push_str(&format!("\nMerged tree: {tree}"));
    }
    if !report.conflicted_files.is_empty() {
        out.push_str(&format!(
            "\nConflicted files: {}",
            report.conflicted_files.join(", ")
        ));
    }
    if !report.structural_conflicts.is_empty() {
        out.push_str(&format!(
            "\nStructural conflicts: {}",
            report.structural_conflicts.join("; ")
        ));
    }
    if report.zero_overlap_lineage_conflict {
        out.push_str("\nZero-overlap lineage conflict detected");
    }
    out
}

fn format_batch_replay(report: &BatchReplayReport) -> String {
    let mut out = format!(
        "Batch replay against '{}' ({} base check(s), {} pairwise check(s), {} conflict(s), {}ms)",
        report.target_base,
        report.base_checks.len(),
        report.pairwise_checks.len(),
        report.total_conflicts,
        report.elapsed_ms
    );
    for entry in &report.base_checks {
        let status = if entry.report.clean {
            "CLEAN"
        } else {
            "CONFLICT"
        };
        out.push_str(&format!(
            "\n  PR #{} ({}) vs {}: {}",
            entry.pr_number, entry.head_ref, report.target_base, status
        ));
    }
    for entry in &report.pairwise_checks {
        let status = if entry.report.clean {
            "CLEAN"
        } else {
            "CONFLICT"
        };
        out.push_str(&format!(
            "\n  PR #{} x PR #{}: {}",
            entry.pr_a, entry.pr_b, status
        ));
    }
    out
}

fn format_gate_report(report: &GateReport) -> String {
    if !report.redacted_summary.trim().is_empty() {
        return report.redacted_summary.trim_end().to_string();
    }
    let status = if report.passed { "PASSED" } else { "FAILED" };
    format!(
        "Clean-room gate {status} (merged_tree={}, suite={})",
        report.merged_tree_oid, report.suite_commit_oid
    )
}

fn format_contract_collisions(
    base_ref: &str,
    branch_a: &str,
    branch_b: &str,
    collisions: &[ContractCollision],
) -> String {
    if collisions.is_empty() {
        return format!(
            "No contract collisions detected between '{branch_a}' and '{branch_b}' (base: '{base_ref}')."
        );
    }
    let mut out = format!(
        "Detected {} contract collision(s) between '{branch_a}' and '{branch_b}' (base: '{base_ref}'):",
        collisions.len()
    );
    for col in collisions {
        out.push_str(&format!(
            "\n  - [{:?}] {} (defined in {}, called at {}:{}) — {}",
            col.kind,
            col.symbol_name,
            col.definition_path,
            col.call_site.path,
            col.call_site.line,
            col.reason
        ));
    }
    out
}
