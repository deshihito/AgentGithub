use agh_core::git_exec::init_test_repo;
use agh_mcp::server::{AgentPhase, JsonRpcResponse, McpServer};
use agh_verify::harness::{ActorRole, VerifyCommand, VerifySuiteConfig, register_suite};
use serde_json::{Value, json};
use std::fs;

fn call_tool(server: &mut McpServer, id: u64, name: &str, arguments: Value) -> (Value, bool) {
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
fn pr_integrate_blocks_merge_on_merge_tree_conflict() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    // Seed a shared file on `main`.
    fs::write(tmp.path().join("shared.txt"), "line1\noriginal\nline3\n").expect("write base");
    repo.run(&["add", "shared.txt"]).expect("git add");
    repo.run(&["commit", "-m", "seed shared.txt"])
        .expect("git commit base");

    // Create conflicting feature branch.
    repo.run(&["checkout", "-b", "feat/conflict"])
        .expect("checkout feat/conflict");
    fs::write(
        tmp.path().join("shared.txt"),
        "line1\nfrom-feature\nline3\n",
    )
    .expect("write feature");
    repo.run(&["add", "shared.txt"]).expect("git add feature");
    repo.run(&["commit", "-m", "feature edit"])
        .expect("git commit feature");

    // Advance `main` with a conflicting edit to the same line.
    repo.run(&["checkout", "main"]).expect("checkout main");
    fs::write(tmp.path().join("shared.txt"), "line1\nfrom-main\nline3\n").expect("write main");
    repo.run(&["add", "shared.txt"]).expect("git add main");
    repo.run(&["commit", "-m", "main edit"])
        .expect("git commit main");

    let mut server = McpServer::new(repo, AgentPhase::All);

    let (pr, is_err) = call_tool(
        &mut server,
        1,
        "pr_upsert",
        json!({
            "title": "Conflicting PR",
            "base": "main",
            "head": "feat/conflict",
            "author": "agent-a"
        }),
    );
    assert!(!is_err);
    assert_eq!(pr["number"], json!(1));

    // Attempt to integrate -> must fail-closed and list `shared.txt`.
    let (merge_resp, is_err) = call_tool(
        &mut server,
        2,
        "pr_integrate",
        json!({ "number": 1, "action": "merge" }),
    );
    assert!(is_err, "merge must be blocked on textual conflict");
    let err_msg = merge_resp["error"].as_str().expect("error string");
    assert!(
        err_msg.contains("shared.txt"),
        "expected conflicting file 'shared.txt' in error, got: {err_msg}"
    );

    // PR must remain OPEN (not marked MERGED).
    let (inspected, is_err) = call_tool(&mut server, 3, "pr_inspect", json!({ "number": 1 }));
    assert!(!is_err);
    assert_eq!(inspected["pr"]["state"], json!("OPEN"));
}

#[test]
fn pr_integrate_enforces_cleanroom_hidden_verify_gate() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    // Seed `status.txt` on `main`.
    fs::write(tmp.path().join("status.txt"), "PENDING\n").expect("write base");
    repo.run(&["add", "status.txt"]).expect("git add");
    repo.run(&["commit", "-m", "seed status.txt"])
        .expect("git commit base");

    // Register a hidden verification suite under `refs/agh/verify/suite` that requires
    // `status.txt` to equal `OK` using an immutable overlay script.
    let suite_cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new(
            "hidden-status-check",
            "sh verify_gate.sh",
        )],
        timeout_secs: 30,
        overlay_files: Vec::new(),
    };
    let overlay_script = b"#!/bin/sh\ngrep -qx 'OK' status.txt\n".to_vec();
    register_suite(
        &repo,
        ActorRole::Admin,
        &suite_cfg,
        &[("verify_gate.sh".to_string(), overlay_script)],
    )
    .expect("register hidden verify suite");

    // Branch 1: failing PR (writes `BROKEN`).
    repo.run(&["checkout", "-b", "feat/failing"])
        .expect("checkout feat/failing");
    fs::write(tmp.path().join("status.txt"), "BROKEN\n").expect("write failing");
    repo.run(&["add", "status.txt"]).expect("git add failing");
    repo.run(&["commit", "-m", "broken status"])
        .expect("git commit failing");

    // Branch 2: passing PR (writes `OK`).
    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "feat/passing"])
        .expect("checkout feat/passing");
    fs::write(tmp.path().join("status.txt"), "OK\n").expect("write passing");
    repo.run(&["add", "status.txt"]).expect("git add passing");
    repo.run(&["commit", "-m", "ok status"])
        .expect("git commit passing");
    repo.run(&["checkout", "main"]).expect("checkout main");

    let mut server = McpServer::new(repo, AgentPhase::All);

    // Upsert PR #1 (failing) and attempt merge -> must be blocked.
    let (pr1, is_err) = call_tool(
        &mut server,
        1,
        "pr_upsert",
        json!({
            "title": "Failing PR",
            "base": "main",
            "head": "feat/failing",
            "author": "agent-a"
        }),
    );
    assert!(!is_err);
    assert_eq!(pr1["number"], json!(1));

    let (fail_merge, is_err) = call_tool(
        &mut server,
        2,
        "pr_integrate",
        json!({ "number": 1, "action": "merge" }),
    );
    assert!(is_err, "failing PR must be blocked by clean-room gate");
    let err_msg = fail_merge["error"].as_str().expect("error string");
    assert!(
        err_msg.contains("hidden-status-check"),
        "expected failed command name in error, got: {err_msg}"
    );
    assert!(
        !err_msg.contains("grep -qx"),
        "error message must not leak hidden verification script source: {err_msg}"
    );

    // Confirm PR #1 stayed OPEN.
    let (inspected1, is_err) = call_tool(&mut server, 3, "pr_inspect", json!({ "number": 1 }));
    assert!(!is_err);
    assert_eq!(inspected1["pr"]["state"], json!("OPEN"));

    // Upsert PR #2 (passing) and merge -> must succeed.
    let (pr2, is_err) = call_tool(
        &mut server,
        4,
        "pr_upsert",
        json!({
            "title": "Passing PR",
            "base": "main",
            "head": "feat/passing",
            "author": "agent-b"
        }),
    );
    assert!(!is_err);
    assert_eq!(pr2["number"], json!(2));

    let (pass_merge, is_err) = call_tool(
        &mut server,
        5,
        "pr_integrate",
        json!({ "number": 2, "action": "merge" }),
    );
    assert!(!is_err, "passing PR should merge: {pass_merge}");
    assert_eq!(pass_merge["state"], json!("MERGED"));
}
