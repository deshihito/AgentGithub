use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

fn agh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_agh")
}

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("create temp dir");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test Agent"]);
    run_git(&["config", "user.email", "agent@example.com"]);
    std::fs::write(dir.path().join("README.md"), "# AgentGithub Test\n").expect("write readme");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial commit"]);
    dir
}

fn run_agh(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new(agh_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run agh binary");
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
fn cli_help_exposes_all_wired_subcommands() {
    let out = Command::new(agh_bin())
        .arg("--help")
        .output()
        .expect("run agh --help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "status", "init", "issue", "pr", "sync", "promote", "mcp", "doctor", "rewind",
    ] {
        assert!(
            help.contains(expected),
            "expected subcommand '{expected}' in help output:\n{help}"
        );
    }
}

#[test]
fn cli_init_issue_status_and_doctor_rebuild_end_to_end() {
    let repo = init_temp_git_repo();

    let init_out = run_agh(repo.path(), &["init"]);
    assert!(
        repo.path().join(".git/agh/config.toml").exists(),
        "init should create .git/agh/config.toml (output: {init_out})"
    );

    let create_out = run_agh(
        repo.path(),
        &[
            "issue",
            "create",
            "--title",
            "Wire unified CLI",
            "--body",
            "Verify end-to-end binary execution",
            "--label",
            "phase:1-core",
        ],
    );
    assert!(
        create_out.contains("#1"),
        "expected issue #1 in create output: {create_out}"
    );

    let list_out = run_agh(
        repo.path(),
        &["issue", "list", "--json", "number,title,state"],
    );
    let parsed: Vec<Value> = serde_json::from_str(&list_out).expect("parse issue list json");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0]["number"], 1);
    assert_eq!(parsed[0]["title"], "Wire unified CLI");

    let status_out = run_agh(repo.path(), &["status"]);
    assert!(status_out.contains("Initialized: true"));
    assert!(status_out.contains("Local issues: 1"));

    let doctor_out = run_agh(repo.path(), &["doctor", "--rebuild-index"]);
    assert!(
        doctor_out.contains("issues_updated=1"),
        "expected rebuild to index 1 issue: {doctor_out}"
    );
}

#[test]
fn cli_mcp_serve_handles_initialize_and_phase_scoped_tools_list() {
    let repo = init_temp_git_repo();
    let _ = run_agh(repo.path(), &["init"]);

    let mut child = Command::new(agh_bin())
        .current_dir(repo.path())
        .args(["mcp", "serve", "--role", "triage"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn agh mcp serve");

    let requests = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n"
    );

    {
        let stdin = child.stdin.as_mut().expect("open stdin");
        stdin.write_all(requests.as_bytes()).expect("write jsonrpc");
    }

    let output = child.wait_with_output().expect("wait for agh mcp serve");
    assert!(
        output.status.success(),
        "agh mcp serve failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines.len(),
        2,
        "expected 2 JSON-RPC responses, got:\n{stdout}"
    );

    let init_resp: Value = serde_json::from_str(lines[0]).expect("parse initialize response");
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "agh-mcp");

    let tools_resp: Value = serde_json::from_str(lines[1]).expect("parse tools/list response");
    assert_eq!(tools_resp["id"], 2);
    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, vec!["issue_list", "issue_get", "issue_mutate"]);
}
