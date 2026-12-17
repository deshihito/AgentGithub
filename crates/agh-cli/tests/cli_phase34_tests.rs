use agh_core::GitRepo;
use agh_core::types::{LineageRecord, now_unix_secs};
use agh_verify::lineage::LineageStore;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn agh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_agh")
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("create temp dir");
    run_git(dir.path(), &["init", "-b", "main"]);
    run_git(dir.path(), &["config", "user.name", "Test Agent"]);
    run_git(dir.path(), &["config", "user.email", "agent@example.com"]);
    fs::write(dir.path().join("README.md"), "# AgentGithub Phase 3-4\n").expect("write readme");
    fs::write(
        dir.path().join("lib.rs"),
        "pub fn compute(a: i32) -> i32 {\n    a + 1\n}\n",
    )
    .expect("write lib.rs");
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "initial commit"]);
    dir
}

fn run_agh_raw(cwd: &Path, args: &[&str]) -> Output {
    Command::new(agh_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run agh binary")
}

fn run_agh(cwd: &Path, args: &[&str]) -> String {
    let out = run_agh_raw(cwd, args);
    assert!(
        out.status.success(),
        "agh {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn cli_help_exposes_phase34_subcommands() {
    let out = Command::new(agh_bin())
        .arg("--help")
        .output()
        .expect("run agh --help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "verify",
        "plan-queue",
        "lineage",
        "context",
        "hooks",
        "status",
        "init",
        "issue",
        "pr",
        "sync",
        "promote",
        "mcp",
        "doctor",
        "rewind",
    ] {
        assert!(
            help.contains(expected),
            "expected subcommand '{expected}' in help output:\n{help}"
        );
    }
}

#[test]
fn cli_verify_replay_clean_vs_conflicting_and_contracts() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    // Branch A: modifies disjoint file `alpha.rs` and changes `compute` signature in `lib.rs`
    run_git(repo.path(), &["checkout", "-b", "feat/alpha"]);
    fs::write(
        repo.path().join("alpha.rs"),
        "pub fn alpha() -> i32 { 1 }\n",
    )
    .expect("write alpha");
    run_git(repo.path(), &["add", "alpha.rs"]);
    run_git(repo.path(), &["commit", "-m", "add alpha"]);

    // Branch B: modifies disjoint file `beta.rs`
    run_git(repo.path(), &["checkout", "main"]);
    run_git(repo.path(), &["checkout", "-b", "feat/beta"]);
    fs::write(repo.path().join("beta.rs"), "pub fn beta() -> i32 { 2 }\n").expect("write beta");
    run_git(repo.path(), &["add", "beta.rs"]);
    run_git(repo.path(), &["commit", "-m", "add beta"]);

    // Clean pairwise replay
    let clean_json = run_agh(
        repo.path(),
        &["verify", "replay", "feat/alpha", "feat/beta", "--json"],
    );
    let clean_val: Value = serde_json::from_str(&clean_json).expect("parse clean replay json");
    assert_eq!(clean_val["clean"], true);
    assert!(clean_val["conflicted_files"].as_array().unwrap().is_empty());

    // Branch C & D: both modify README.md differently -> conflict
    run_git(repo.path(), &["checkout", "main"]);
    run_git(repo.path(), &["checkout", "-b", "feat/conflict-a"]);
    fs::write(repo.path().join("README.md"), "# Variant A\n").expect("write conflict-a");
    run_git(repo.path(), &["add", "README.md"]);
    run_git(repo.path(), &["commit", "-m", "edit readme A"]);

    run_git(repo.path(), &["checkout", "main"]);
    run_git(repo.path(), &["checkout", "-b", "feat/conflict-b"]);
    fs::write(repo.path().join("README.md"), "# Variant B\n").expect("write conflict-b");
    run_git(repo.path(), &["add", "README.md"]);
    run_git(repo.path(), &["commit", "-m", "edit readme B"]);

    let conflict_json = run_agh(
        repo.path(),
        &[
            "verify",
            "replay",
            "feat/conflict-a",
            "feat/conflict-b",
            "--json",
        ],
    );
    let conflict_val: Value =
        serde_json::from_str(&conflict_json).expect("parse conflict replay json");
    assert_eq!(conflict_val["clean"], false);
    let conflicted_files = conflict_val["conflicted_files"].as_array().unwrap();
    assert!(
        conflicted_files
            .iter()
            .any(|v| v.as_str() == Some("README.md")),
        "expected README.md in conflicted_files: {conflict_val}"
    );

    // Contract collision check: producer changes arity of `compute`, consumer calls `compute(1)`
    run_git(repo.path(), &["checkout", "main"]);
    run_git(repo.path(), &["checkout", "-b", "feat/producer"]);
    fs::write(
        repo.path().join("lib.rs"),
        "pub fn compute(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    )
    .expect("write producer lib.rs");
    run_git(repo.path(), &["add", "lib.rs"]);
    run_git(repo.path(), &["commit", "-m", "change compute arity"]);

    run_git(repo.path(), &["checkout", "main"]);
    run_git(repo.path(), &["checkout", "-b", "feat/consumer"]);
    fs::write(
        repo.path().join("caller.rs"),
        "pub fn call_it() -> i32 {\n    compute(42)\n}\n",
    )
    .expect("write caller.rs");
    run_git(repo.path(), &["add", "caller.rs"]);
    run_git(repo.path(), &["commit", "-m", "call compute with 1 arg"]);

    let contracts_json = run_agh(
        repo.path(),
        &[
            "verify",
            "contracts",
            "main",
            "feat/producer",
            "feat/consumer",
            "--json",
        ],
    );
    let collisions: Vec<Value> =
        serde_json::from_str(&contracts_json).expect("parse contracts json");
    assert!(
        !collisions.is_empty(),
        "expected contract collision between feat/producer and feat/consumer"
    );
    assert_eq!(collisions[0]["symbol_name"], "compute");
}

#[test]
fn cli_verify_register_suite_and_gate_end_to_end() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    // Create an overlay check script in a separate temp dir
    let overlay_dir = TempDir::new().expect("create overlay dir");
    let overlay_script = overlay_dir.path().join("check.sh");
    fs::write(
        &overlay_script,
        "#!/bin/sh\ngrep -q 'PASS_TOKEN' status.txt\n",
    )
    .expect("write overlay script");
    let overlay_arg = format!("check.sh={}", overlay_script.display());

    let reg_out = run_agh(
        repo.path(),
        &[
            "verify",
            "register-suite",
            "--name",
            "token-check",
            "--cmd",
            "sh check.sh",
            "--timeout",
            "30",
            "--overlay",
            &overlay_arg,
        ],
    );
    assert!(
        reg_out.contains("token-check"),
        "expected suite name in register output: {reg_out}"
    );

    // Passing branch
    run_git(repo.path(), &["checkout", "-b", "feat/good"]);
    fs::write(repo.path().join("status.txt"), "PASS_TOKEN\n").expect("write good status");
    run_git(repo.path(), &["add", "status.txt"]);
    run_git(repo.path(), &["commit", "-m", "add passing status"]);

    let pass_json = run_agh(
        repo.path(),
        &["verify", "gate", "feat/good", "--base", "main", "--json"],
    );
    let pass_val: Value = serde_json::from_str(&pass_json).expect("parse passing gate json");
    assert_eq!(pass_val["passed"], true);

    // Failing branch
    run_git(repo.path(), &["checkout", "main"]);
    run_git(repo.path(), &["checkout", "-b", "feat/bad"]);
    fs::write(repo.path().join("status.txt"), "FAIL_TOKEN\n").expect("write bad status");
    run_git(repo.path(), &["add", "status.txt"]);
    run_git(repo.path(), &["commit", "-m", "add failing status"]);

    let fail_out = run_agh_raw(
        repo.path(),
        &["verify", "gate", "feat/bad", "--base", "main", "--json"],
    );
    assert!(
        !fail_out.status.success(),
        "expected non-zero exit when clean-room gate fails"
    );
    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    let fail_val: Value = serde_json::from_str(&fail_stdout).expect("parse failing gate json");
    assert_eq!(fail_val["passed"], false);
}

#[test]
fn cli_context_checkpoint_list_retrieve_and_rewind_end_to_end() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    run_git(repo.path(), &["checkout", "-b", "feat/ctx"]);
    fs::write(repo.path().join("step.txt"), "step 1\n").expect("write step 1");
    run_git(repo.path(), &["add", "step.txt"]);
    run_git(repo.path(), &["commit", "-m", "step 1"]);
    let commit1 = run_git(repo.path(), &["rev-parse", "HEAD"]);

    let cp1_json = run_agh(
        repo.path(),
        &[
            "context",
            "checkpoint",
            "--branch",
            "feat/ctx",
            "--roadmap",
            "Ship Phase 4 CLI",
            "--summary",
            "Completed step 1",
            "--trace",
            "OBS: created step.txt",
            "--pr",
            "7",
            "--json",
        ],
    );
    let cp1_val: Value = serde_json::from_str(&cp1_json).expect("parse cp1 json");
    let cp1_id = cp1_val["checkpoint_id"]
        .as_str()
        .expect("checkpoint_id")
        .to_string();

    // Advance branch to step 2 and record a second checkpoint
    fs::write(repo.path().join("step.txt"), "step 2\n").expect("write step 2");
    run_git(repo.path(), &["add", "step.txt"]);
    run_git(repo.path(), &["commit", "-m", "step 2"]);

    let cp2_json = run_agh(
        repo.path(),
        &[
            "context",
            "checkpoint",
            "--branch",
            "feat/ctx",
            "--roadmap",
            "Ship Phase 4 CLI",
            "--summary",
            "Completed step 2",
            "--trace",
            "OBS: updated step.txt",
            "--json",
        ],
    );
    let cp2_val: Value = serde_json::from_str(&cp2_json).expect("parse cp2 json");
    let cp2_id = cp2_val["checkpoint_id"]
        .as_str()
        .expect("checkpoint_id")
        .to_string();
    assert_ne!(cp1_id, cp2_id);

    // List checkpoints
    let list_json = run_agh(repo.path(), &["context", "list", "feat/ctx", "--json"]);
    let list_val: Vec<Value> = serde_json::from_str(&list_json).expect("parse list json");
    assert_eq!(list_val.len(), 2);

    // Retrieve latest summary
    let ret_latest_json = run_agh(
        repo.path(),
        &[
            "context", "retrieve", "feat/ctx", "--tier", "summary", "--json",
        ],
    );
    let ret_latest: Value = serde_json::from_str(&ret_latest_json).expect("parse retrieve json");
    assert_eq!(ret_latest["checkpoint_id"], cp2_id);
    assert_eq!(ret_latest["content"], "Completed step 2");

    // Retrieve specific earlier checkpoint
    let ret_cp1_json = run_agh(
        repo.path(),
        &[
            "context",
            "retrieve",
            "feat/ctx",
            "--checkpoint",
            &cp1_id,
            "--tier",
            "roadmap",
            "--json",
        ],
    );
    let ret_cp1: Value = serde_json::from_str(&ret_cp1_json).expect("parse retrieve cp1 json");
    assert_eq!(ret_cp1["checkpoint_id"], cp1_id);
    assert_eq!(ret_cp1["content"], "Ship Phase 4 CLI");

    // Rewind back to cp1
    let rewind_out = run_agh(repo.path(), &["rewind", "feat/ctx", &cp1_id]);
    assert!(
        rewind_out.contains(&cp1_id),
        "expected checkpoint id in rewind output: {rewind_out}"
    );
    let head_after = run_git(repo.path(), &["rev-parse", "HEAD"]);
    assert_eq!(head_after, commit1);
    assert_eq!(
        fs::read_to_string(repo.path().join("step.txt")).expect("read step.txt"),
        "step 1\n"
    );
}

#[test]
fn cli_plan_queue_lineage_export_and_hooks_end_to_end() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    // Create two local PR branches modifying the same file so plan-queue serializes them
    run_git(repo.path(), &["checkout", "-b", "feat/pr1"]);
    fs::write(repo.path().join("shared.rs"), "pub fn v1() {}\n").expect("write shared v1");
    run_git(repo.path(), &["add", "shared.rs"]);
    run_git(repo.path(), &["commit", "-m", "pr1 commit"]);
    let _ = run_agh(
        repo.path(),
        &[
            "pr", "create", "--base", "main", "--head", "feat/pr1", "--title", "PR 1",
        ],
    );

    run_git(repo.path(), &["checkout", "main"]);
    run_git(repo.path(), &["checkout", "-b", "feat/pr2"]);
    fs::write(repo.path().join("shared.rs"), "pub fn v2() {}\n").expect("write shared v2");
    run_git(repo.path(), &["add", "shared.rs"]);
    run_git(repo.path(), &["commit", "-m", "pr2 commit"]);
    let _ = run_agh(
        repo.path(),
        &[
            "pr", "create", "--base", "main", "--head", "feat/pr2", "--title", "PR 2",
        ],
    );

    // Record a historical lineage conflict on `shared.rs`
    let git_repo = GitRepo::discover(repo.path()).expect("discover git repo");
    let store = LineageStore::new(&git_repo);
    let rec = LineageRecord {
        id: "lin-001".to_string(),
        base_oid: run_git(repo.path(), &["rev-parse", "main"]),
        head_a: "feat/pr1".to_string(),
        head_b: "feat/pr2".to_string(),
        pr_a: 1,
        pr_b: 2,
        authored_files_a: vec!["shared.rs".to_string()],
        authored_files_b: vec!["shared.rs".to_string()],
        conflicted: true,
        conflict_files: vec!["shared.rs".to_string()],
        structural_conflicts: Vec::new(),
        verify_passed: Some(false),
        created_at: now_unix_secs(),
    };
    store.record(&rec).expect("record lineage");

    // Export lineage JSONL
    let jsonl = run_agh(repo.path(), &["lineage", "export"]);
    let lines: Vec<&str> = jsonl.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "expected 1 JSONL line, got:\n{jsonl}");
    let exported: Value = serde_json::from_str(lines[0]).expect("parse lineage jsonl");
    assert_eq!(exported["id"], "lin-001");
    assert_eq!(exported["conflicted"], true);

    // Verify replay-all on open PRs
    let replay_all_json = run_agh(
        repo.path(),
        &["verify", "replay-all", "--base", "main", "--json"],
    );
    let replay_all_val: Value =
        serde_json::from_str(&replay_all_json).expect("parse replay-all json");
    assert_eq!(replay_all_val["base_checks"].as_array().unwrap().len(), 2);
    assert_eq!(
        replay_all_val["pairwise_checks"].as_array().unwrap().len(),
        1
    );

    // Run plan-queue: PR 1 and PR 2 both touch `shared.rs` with 100% hotspot history -> 2 waves
    let plan_json = run_agh(
        repo.path(),
        &[
            "plan-queue",
            "--base",
            "main",
            "--threshold",
            "0.5",
            "--json",
        ],
    );
    let plan_val: Value = serde_json::from_str(&plan_json).expect("parse plan-queue json");
    assert_eq!(
        plan_val["waves"].as_array().unwrap().len(),
        2,
        "expected PR 1 and PR 2 to be serialized into 2 waves: {plan_val}"
    );

    // Run hooks: configure a sync hook in .git/agh/hooks.toml and dispatch it
    fs::write(
        repo.path().join(".git/agh/hooks.toml"),
        "max_rounds = 2\n\n[[on_pr_opened]]\nname = \"echo-hook\"\ncommand = \"sh\"\nargs = [\"-c\", \"echo hook-fired\"]\nmode = \"sync\"\n",
    )
    .expect("write hooks.toml");

    let hook_json = run_agh(
        repo.path(),
        &["hooks", "run", "on_pr_opened", "--entity", "pr-1", "--json"],
    );
    let hook_val: Value = serde_json::from_str(&hook_json).expect("parse hook outcome json");
    assert_eq!(hook_val["Executed"]["entity_id"], "pr-1");
    assert_eq!(hook_val["Executed"]["round"], 1);

    // Also ensure `on_pr_merged` is accepted cleanly
    let merged_json = run_agh(
        repo.path(),
        &["hooks", "run", "on_pr_merged", "--entity", "pr-1", "--json"],
    );
    let merged_val: Value = serde_json::from_str(&merged_json).expect("parse merged hook json");
    assert_eq!(merged_val, "NoHooks");
}
