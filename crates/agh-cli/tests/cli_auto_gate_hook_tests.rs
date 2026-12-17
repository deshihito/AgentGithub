use agh_core::GitRepo;
use agh_mcp::server::{AgentPhase, JsonRpcResponse, McpServer};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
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
    fs::write(dir.path().join("README.md"), "# AgentGithub Test\n").expect("write readme");
    run_git(dir.path(), &["add", "README.md"]);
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

fn write_executable_script(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod +x");
}

fn call_mcp_tool(server: &mut McpServer, id: u64, name: &str, arguments: Value) -> (Value, bool) {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    })
    .to_string();
    let raw = server.handle_line(&req).expect("MCP response");
    let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse JSON-RPC response");
    assert!(
        resp.error.is_none(),
        "unexpected RPC error: {:?}",
        resp.error
    );
    let result = resp.result.as_ref().expect("result");
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result["content"][0]["text"]
        .as_str()
        .expect("tool content text");
    let payload: Value = serde_json::from_str(text).expect("valid JSON tool payload");
    (payload, is_error)
}

#[test]
fn pr_merge_enforces_cleanroom_verify_gate_and_supports_fix_or_skip_verify() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    // Register an immutable clean-room verification suite requiring `status.txt` == `READY`.
    let overlay_dir = TempDir::new().expect("overlay dir");
    let overlay_script = overlay_dir.path().join("verify_ready.sh");
    fs::write(&overlay_script, "#!/bin/sh\ngrep -qx 'READY' status.txt\n")
        .expect("write overlay script");
    let overlay_arg = format!("verify_ready.sh={}", overlay_script.display());

    let _ = run_agh(
        repo.path(),
        &[
            "verify",
            "register-suite",
            "--name",
            "ready-token-gate",
            "--cmd",
            "sh verify_ready.sh",
            "--timeout",
            "30",
            "--overlay",
            &overlay_arg,
        ],
    );

    // Create PR #1 with a failing `status.txt` inside its managed worktree.
    let _ = run_agh(
        repo.path(),
        &[
            "pr",
            "create",
            "--base",
            "main",
            "--head",
            "feat/gated",
            "--title",
            "Gated feature",
        ],
    );
    let pr1_json: Value =
        serde_json::from_str(&run_agh(repo.path(), &["pr", "view", "1", "--json"]))
            .expect("parse pr1 json");
    let wt1_path = std::path::PathBuf::from(
        pr1_json["worktree_path"]
            .as_str()
            .expect("managed worktree path"),
    );
    assert!(wt1_path.exists());

    fs::write(wt1_path.join("status.txt"), "BROKEN\n").expect("write broken status");
    run_git(&wt1_path, &["add", "status.txt"]);
    run_git(&wt1_path, &["commit", "-m", "feat: add broken status"]);

    // 1. `agh pr merge 1` without `--skip-verify` must fail-closed, preserve worktree, and keep PR open.
    let blocked = run_agh_raw(repo.path(), &["pr", "merge", "1", "--squash"]);
    assert!(
        !blocked.status.success(),
        "expected agh pr merge to fail when clean-room verification fails"
    );
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("ready-token-gate"),
        "expected failed command name in stderr: {stderr}"
    );
    assert!(
        !stderr.contains("grep -qx"),
        "stderr must not leak hidden overlay script source: {stderr}"
    );
    assert!(
        wt1_path.exists(),
        "managed worktree must not be deleted when verification fails"
    );

    let after_fail: Value =
        serde_json::from_str(&run_agh(repo.path(), &["pr", "view", "1", "--json"]))
            .expect("parse pr1 after fail");
    assert_eq!(after_fail["state"], "OPEN");
    assert!(!repo.path().join("status.txt").exists());

    // 2. Fixing the commit in the preserved worktree allows `agh pr merge 1` to pass automatically!
    fs::write(wt1_path.join("status.txt"), "READY\n").expect("write ready status");
    run_git(&wt1_path, &["add", "status.txt"]);
    run_git(&wt1_path, &["commit", "-m", "fix: satisfy ready token"]);

    let merged_out = run_agh(
        repo.path(),
        &["pr", "merge", "1", "--squash", "--delete-branch"],
    );
    assert!(merged_out.contains("Merged PR #1 into main via squash"));
    assert_eq!(
        fs::read_to_string(repo.path().join("status.txt")).expect("read merged status.txt"),
        "READY\n"
    );
    assert!(!wt1_path.exists());

    // 3. Create PR #2 that intentionally violates the gate and confirm `--skip-verify` overrides it.
    let _ = run_agh(
        repo.path(),
        &[
            "pr",
            "create",
            "--base",
            "main",
            "--head",
            "feat/emergency-override",
            "--title",
            "Emergency hotfix",
        ],
    );
    let pr2_json: Value =
        serde_json::from_str(&run_agh(repo.path(), &["pr", "view", "2", "--json"]))
            .expect("parse pr2 json");
    let wt2_path = std::path::PathBuf::from(
        pr2_json["worktree_path"]
            .as_str()
            .expect("managed worktree 2 path"),
    );
    fs::write(wt2_path.join("status.txt"), "EMERGENCY_BYPASS\n").expect("write bypass status");
    run_git(&wt2_path, &["add", "status.txt"]);
    run_git(&wt2_path, &["commit", "-m", "hotfix: override status"]);

    let blocked_2 = run_agh_raw(repo.path(), &["pr", "merge", "2", "--squash"]);
    assert!(!blocked_2.status.success());

    let override_out = run_agh(
        repo.path(),
        &[
            "pr",
            "merge",
            "2",
            "--squash",
            "--skip-verify",
            "--delete-branch",
        ],
    );
    assert!(override_out.contains("Merged PR #2 into main via squash"));
    assert_eq!(
        fs::read_to_string(repo.path().join("status.txt")).expect("read overridden status.txt"),
        "EMERGENCY_BYPASS\n"
    );
}

#[test]
fn pr_merge_blocks_on_merge_tree_conflict_without_dirtying_worktree() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    fs::write(repo.path().join("shared.txt"), "line1\nbase\nline3\n").expect("seed shared.txt");
    run_git(repo.path(), &["add", "shared.txt"]);
    run_git(repo.path(), &["commit", "-m", "seed shared.txt"]);

    // Spawn PR #1 before `main` advances.
    let _ = run_agh(
        repo.path(),
        &[
            "pr",
            "create",
            "--base",
            "main",
            "--head",
            "feat/conflict-branch",
            "--title",
            "Conflicting PR",
        ],
    );
    let pr_json: Value =
        serde_json::from_str(&run_agh(repo.path(), &["pr", "view", "1", "--json"]))
            .expect("parse pr json");
    let wt_path = std::path::PathBuf::from(
        pr_json["worktree_path"]
            .as_str()
            .expect("managed worktree path"),
    );

    fs::write(wt_path.join("shared.txt"), "line1\nfrom-pr\nline3\n").expect("edit in pr worktree");
    run_git(&wt_path, &["add", "shared.txt"]);
    run_git(&wt_path, &["commit", "-m", "feat: pr edit"]);

    // Advance `main` with a conflicting edit on the same line.
    fs::write(repo.path().join("shared.txt"), "line1\nfrom-main\nline3\n").expect("edit on main");
    run_git(repo.path(), &["add", "shared.txt"]);
    run_git(repo.path(), &["commit", "-m", "main conflicting edit"]);
    let main_oid_before = run_git(repo.path(), &["rev-parse", "main"]);

    // Attempt `agh pr merge 1` -> must fail-closed via headless `git merge-tree` replay.
    let conflict_out = run_agh_raw(repo.path(), &["pr", "merge", "1", "--squash"]);
    assert!(
        !conflict_out.status.success(),
        "expected conflicting PR merge to be blocked"
    );
    let stderr = String::from_utf8_lossy(&conflict_out.stderr);
    assert!(
        stderr.contains("shared.txt"),
        "expected conflicting file 'shared.txt' in error output: {stderr}"
    );

    // Main branch HEAD, working tree cleanliness, PR state, and PR worktree must all be untouched.
    assert_eq!(
        run_git(repo.path(), &["rev-parse", "main"]),
        main_oid_before
    );
    assert!(
        run_git(repo.path(), &["status", "--porcelain"]).is_empty(),
        "main working tree must remain completely clean after headless conflict rejection"
    );
    assert!(wt_path.exists());
    let after_json: Value =
        serde_json::from_str(&run_agh(repo.path(), &["pr", "view", "1", "--json"]))
            .expect("parse pr after conflict");
    assert_eq!(after_json["state"], "OPEN");
}

#[test]
fn hooks_toml_auto_dispatches_across_cli_and_mcp_and_trips_circuit_breaker() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    let markers_dir = TempDir::new().expect("markers dir");
    let log_path = markers_dir.path().join("events.log");
    let script_path = markers_dir.path().join("record_hook.sh");

    write_executable_script(
        &script_path,
        &format!(
            r#"#!/bin/sh
printf "%s|%s|round=%s|issue=%s|title=%s|pr=%s|branch=%s|base=%s\n" \
  "$AGH_HOOK_EVENT" "$AGH_ENTITY_ID" "$AGH_HOOK_ROUND" \
  "${{AGH_ISSUE_NUMBER:-}}" "${{AGH_ISSUE_TITLE:-}}" \
  "${{AGH_PR_NUMBER:-}}" "${{AGH_PR_BRANCH:-}}" "${{AGH_BASE_BRANCH:-}}" >> "{}"
"#,
            log_path.display()
        ),
    );

    let hooks_toml = format!(
        r#"
max_rounds = 2

[[on_issue_created]]
name = "issue-recorder"
command = "{script}"
mode = "sync"

[[on_pr_opened]]
name = "pr-opened-recorder"
command = "{script}"
mode = "sync"

[[on_pr_updated]]
name = "pr-updated-recorder"
command = "{script}"
mode = "sync"

[[on_review_submitted]]
name = "review-recorder"
command = "{script}"
mode = "sync"
max_rounds = 2
"#,
        script = script_path.display()
    );
    fs::write(repo.path().join(".git/agh/hooks.toml"), hooks_toml).expect("write hooks.toml");

    // 1. CLI `agh issue create` automatically fires `on_issue_created`.
    let _ = run_agh(
        repo.path(),
        &[
            "issue",
            "create",
            "--title",
            "Auto hook issue",
            "--body",
            "Triggers on_issue_created",
        ],
    );

    // 2. CLI `agh pr create` automatically fires `on_pr_opened`.
    let _ = run_agh(
        repo.path(),
        &[
            "pr",
            "create",
            "--base",
            "main",
            "--head",
            "feat/hooked",
            "--title",
            "Hooked PR",
        ],
    );

    // 3. CLI `agh pr review` fires `on_review_submitted` for rounds 1 and 2, then trips circuit breaker on round 3!
    let _ = run_agh(
        repo.path(),
        &[
            "pr",
            "review",
            "1",
            "--request-changes",
            "--body",
            "Round 1 feedback",
        ],
    );
    let _ = run_agh(
        repo.path(),
        &[
            "pr",
            "review",
            "1",
            "--request-changes",
            "--body",
            "Round 2 feedback",
        ],
    );

    let round3_out = run_agh_raw(
        repo.path(),
        &[
            "pr",
            "review",
            "1",
            "--request-changes",
            "--body",
            "Round 3 infinite loop",
        ],
    );
    assert!(
        !round3_out.status.success(),
        "expected round 3 review to trip max_rounds=2 circuit breaker"
    );
    let round3_stderr = String::from_utf8_lossy(&round3_out.stderr);
    assert!(
        round3_stderr.contains("circuit breaker"),
        "expected circuit breaker message in stderr: {round3_stderr}"
    );

    let recorded = fs::read_to_string(&log_path).expect("read hook log");
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(
        lines,
        vec![
            "on_issue_created|issue-1|round=1|issue=1|title=Auto hook issue|pr=|branch=|base=",
            "on_pr_opened|pr-1|round=1|issue=|title=|pr=1|branch=feat/hooked|base=main",
            "on_review_submitted|pr-1|round=1|issue=|title=|pr=1|branch=feat/hooked|base=",
            "on_review_submitted|pr-1|round=2|issue=|title=|pr=1|branch=feat/hooked|base=",
        ],
        "unexpected CLI hook invocation log:\n{recorded}"
    );

    // 4. Verify MCP server also auto-dispatches `on_issue_created`, `on_pr_opened`, `on_pr_updated`,
    //    and `on_review_submitted` (including circuit-breaker enforcement).
    let git_repo = GitRepo::discover(repo.path()).expect("discover repo");
    let mut mcp = McpServer::new(git_repo, AgentPhase::All);

    let (mcp_issue, is_err) = call_mcp_tool(
        &mut mcp,
        1,
        "issue_mutate",
        json!({
            "action": "create",
            "title": "MCP Issue",
            "body": "Created over MCP"
        }),
    );
    assert!(!is_err, "unexpected MCP issue create error: {mcp_issue}");
    assert_eq!(mcp_issue["number"], json!(2));

    let (mcp_pr, is_err) = call_mcp_tool(
        &mut mcp,
        2,
        "pr_upsert",
        json!({
            "title": "MCP PR",
            "base": "main",
            "head": "feat/hooked"
        }),
    );
    assert!(!is_err, "unexpected MCP pr_upsert create error: {mcp_pr}");
    assert_eq!(mcp_pr["number"], json!(2));

    let (mcp_pr_upd, is_err) = call_mcp_tool(
        &mut mcp,
        3,
        "pr_upsert",
        json!({
            "number": 2,
            "title": "MCP PR v2",
            "base": "main",
            "head": "feat/hooked"
        }),
    );
    assert!(
        !is_err,
        "unexpected MCP pr_upsert update error: {mcp_pr_upd}"
    );

    for req_id in [4u64, 5u64] {
        let (rev_payload, rev_err) = call_mcp_tool(
            &mut mcp,
            req_id,
            "pr_review",
            json!({
                "number": 2,
                "decision": "CHANGES_REQUESTED",
                "body": "Needs another pass"
            }),
        );
        assert!(!rev_err, "unexpected MCP pr_review error: {rev_payload}");
    }

    // 3rd MCP review on PR #2 must trip `max_rounds = 2` circuit breaker!
    let (breaker_payload, breaker_err) = call_mcp_tool(
        &mut mcp,
        6,
        "pr_review",
        json!({
            "number": 2,
            "decision": "CHANGES_REQUESTED",
            "body": "Looping forever"
        }),
    );
    assert!(breaker_err, "expected MCP circuit breaker error on round 3");
    assert!(
        breaker_payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("circuit breaker"),
        "expected circuit breaker error payload, got: {breaker_payload}"
    );

    let recorded_all = fs::read_to_string(&log_path).expect("read full hook log");
    let all_lines: Vec<&str> = recorded_all.lines().collect();
    assert_eq!(
        all_lines,
        vec![
            "on_issue_created|issue-1|round=1|issue=1|title=Auto hook issue|pr=|branch=|base=",
            "on_pr_opened|pr-1|round=1|issue=|title=|pr=1|branch=feat/hooked|base=main",
            "on_review_submitted|pr-1|round=1|issue=|title=|pr=1|branch=feat/hooked|base=",
            "on_review_submitted|pr-1|round=2|issue=|title=|pr=1|branch=feat/hooked|base=",
            "on_issue_created|issue-2|round=1|issue=2|title=MCP Issue|pr=|branch=|base=",
            "on_pr_opened|pr-2|round=1|issue=|title=|pr=2|branch=feat/hooked|base=main",
            "on_pr_updated|pr-2|round=1|issue=|title=|pr=2|branch=feat/hooked|base=main",
            "on_review_submitted|pr-2|round=1|issue=|title=|pr=2|branch=feat/hooked|base=",
            "on_review_submitted|pr-2|round=2|issue=|title=|pr=2|branch=feat/hooked|base=",
        ],
        "unexpected combined CLI + MCP hook invocation log:\n{recorded_all}"
    );
}

#[test]
fn failing_sync_hook_surfaces_error_on_cli_and_mcp() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    let hooks_toml = r#"
max_rounds = 3

[[on_issue_created]]
name = "rejecting-triage-hook"
command = "sh"
args = ["-c", "echo 'policy violation' >&2; exit 7"]
mode = "sync"
"#;
    fs::write(repo.path().join(".git/agh/hooks.toml"), hooks_toml).expect("write hooks.toml");

    let cli_out = run_agh_raw(
        repo.path(),
        &["issue", "create", "--title", "Blocked by sync hook"],
    );
    assert!(!cli_out.status.success());
    let stderr = String::from_utf8_lossy(&cli_out.stderr);
    assert!(
        stderr.contains("sync hook failed") && stderr.contains("policy violation"),
        "expected sync hook failure details in stderr: {stderr}"
    );

    let git_repo = GitRepo::discover(repo.path()).expect("discover repo");
    let mut mcp = McpServer::new(git_repo, AgentPhase::All);
    let (payload, is_err) = call_mcp_tool(
        &mut mcp,
        1,
        "issue_mutate",
        json!({
            "action": "create",
            "title": "Blocked over MCP"
        }),
    );
    assert!(is_err);
    let err_str = payload["error"].as_str().unwrap_or_default();
    assert!(
        err_str.contains("sync hook failed") && err_str.contains("policy violation"),
        "expected sync hook failure in MCP error: {payload}"
    );
}
