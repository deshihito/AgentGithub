use agh_core::git_exec::init_test_repo;
use agh_mcp::server::{
    AgentPhase, JsonRpcResponse, MAX_SCHEMA_TOKENS, MCP_PROTOCOL_VERSION, McpServer,
    estimate_schema_tokens,
};
use serde_json::{Value, json};
use std::io::Cursor;

fn parse_tool_payload(resp: &JsonRpcResponse) -> (Value, bool) {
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
fn schema_token_budget_hard_gate() {
    let all_tools = McpServer::tools_for_phase(AgentPhase::All);
    assert_eq!(all_tools.len(), 8);

    let all_tokens = estimate_schema_tokens(&all_tools);
    assert!(
        all_tokens < MAX_SCHEMA_TOKENS,
        "full 8-tool MCP schema exceeded {MAX_SCHEMA_TOKENS} token hard gate: {all_tokens}"
    );

    for phase in [AgentPhase::Triage, AgentPhase::Coding, AgentPhase::Review] {
        let phase_tools = McpServer::tools_for_phase(phase);
        assert!(
            !phase_tools.is_empty() && phase_tools.len() < all_tools.len(),
            "phase {phase:?} should expose a strict non-empty subset"
        );
        let phase_tokens = estimate_schema_tokens(&phase_tools);
        assert!(
            phase_tokens < all_tokens,
            "phase {phase:?} tokens ({phase_tokens}) must be smaller than All ({all_tokens})"
        );
    }

    // Ensure descriptions remain ultra-terse (interface-only, zero tutorial prose).
    for tool in &all_tools {
        assert!(
            tool.description.len() <= 64,
            "tool '{}' description too verbose ({} chars): {}",
            tool.name,
            tool.description.len(),
            tool.description
        );
    }
}

#[test]
fn phase_gating_blocks_disallowed_tools() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::Triage);

    let call_line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "pr_integrate",
            "arguments": { "number": 1 }
        }
    })
    .to_string();

    let raw = server.handle_line(&call_line).expect("response");
    let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse response");
    let err = resp.error.expect("expected phase-gating error");
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("pr_integrate"));
}

#[test]
fn full_jsonrpc_stdio_roundtrip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": MCP_PROTOCOL_VERSION }
        }),
        // Notification (no `id`) must produce no output frame.
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "ping"
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": { "phase": "triage" }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
            "params": { "phase": "coding" }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/list",
            "params": { "phase": "review" }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/list"
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "issue_mutate",
                "arguments": {
                    "action": "create",
                    "title": "Add phase-scoped MCP server",
                    "body": "Keep schema under 1500 tokens",
                    "author": "planner",
                    "labels": ["phase-2", "mcp"]
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "issue_mutate",
                "arguments": {
                    "action": "comment",
                    "number": 1,
                    "author": "coder",
                    "body": "Working on server.rs"
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "issue_list",
                "arguments": { "state": "OPEN", "label": "mcp" }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "issue_get",
                "arguments": { "number": 1 }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "workspace_claim",
                "arguments": {
                    "owner": "agent-a",
                    "task": "implement mcp server",
                    "paths": ["crates/agh-mcp/src/server.rs"],
                    "mode": "write"
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "workspace_claim",
                "arguments": {
                    "owner": "agent-b",
                    "task": "concurrent edit",
                    "paths": ["crates/agh-mcp/src/server.rs"],
                    "mode": "write"
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "pr_upsert",
                "arguments": {
                    "title": "feat(mcp): phase-scoped server",
                    "body": "Closes #1",
                    "base": "main",
                    "head": "feat/phase-2-1-mcp-server",
                    "author": "agent-a",
                    "issue": 1
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "pr_inspect",
                "arguments": { "number": 1, "include_diff": true }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": "pr_review",
                "arguments": {
                    "number": 1,
                    "decision": "CHANGES_REQUESTED",
                    "body": "Add token budget test",
                    "author": "reviewer-1",
                    "path": "crates/agh-mcp/src/server.rs",
                    "line": 42
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {
                "name": "pr_integrate",
                "arguments": { "number": 1, "action": "merge" }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 17,
            "method": "tools/call",
            "params": {
                "name": "pr_review",
                "arguments": {
                    "number": 1,
                    "decision": "APPROVED",
                    "body": "LGTM",
                    "author": "reviewer-1"
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 18,
            "method": "tools/call",
            "params": {
                "name": "pr_integrate",
                "arguments": { "number": 1, "action": "merge" }
            }
        }),
    ];

    let mut input = String::new();
    for req in &requests {
        input.push_str(&req.to_string());
        input.push('\n');
    }

    let mut server = McpServer::new(repo.clone(), AgentPhase::All);
    let mut out_buf = Vec::new();
    server
        .serve_stdio(Cursor::new(input.as_bytes()), &mut out_buf)
        .expect("serve_stdio");

    let out_str = String::from_utf8(out_buf).expect("utf8");
    let responses: Vec<JsonRpcResponse> = out_str
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid response JSON"))
        .collect();

    // 19 frames sent, 1 notification -> 18 responses.
    assert_eq!(responses.len(), 18);

    // 1: initialize
    assert_eq!(responses[0].id, json!(1));
    assert_eq!(
        responses[0].result.as_ref().unwrap()["protocolVersion"],
        json!(MCP_PROTOCOL_VERSION)
    );

    // 2: ping
    assert_eq!(responses[1].id, json!(2));
    assert_eq!(responses[1].result.as_ref().unwrap(), &json!({}));

    // 3..6: tools/list across Triage, Coding, Review, All
    let triage_tools = responses[2].result.as_ref().unwrap()["tools"]
        .as_array()
        .unwrap();
    let coding_tools = responses[3].result.as_ref().unwrap()["tools"]
        .as_array()
        .unwrap();
    let review_tools = responses[4].result.as_ref().unwrap()["tools"]
        .as_array()
        .unwrap();
    let all_tools = responses[5].result.as_ref().unwrap()["tools"]
        .as_array()
        .unwrap();
    assert_eq!(triage_tools.len(), 3);
    assert_eq!(coding_tools.len(), 4);
    assert_eq!(review_tools.len(), 4);
    assert_eq!(all_tools.len(), 8);

    // 7: issue_mutate create
    let (created_issue, is_err) = parse_tool_payload(&responses[6]);
    assert!(!is_err);
    assert_eq!(created_issue["number"], json!(1));
    assert_eq!(created_issue["state"], json!("OPEN"));

    // 8: issue_mutate comment
    let (commented_issue, is_err) = parse_tool_payload(&responses[7]);
    assert!(!is_err);
    assert_eq!(commented_issue["comments"].as_array().unwrap().len(), 1);

    // 9: issue_list
    let (listed, is_err) = parse_tool_payload(&responses[8]);
    assert!(!is_err);
    assert_eq!(listed["issues"].as_array().unwrap().len(), 1);

    // 10: issue_get
    let (fetched_issue, is_err) = parse_tool_payload(&responses[9]);
    assert!(!is_err);
    assert_eq!(fetched_issue["title"], json!("Add phase-scoped MCP server"));

    // 11 & 12: workspace_claim (independent -> serialize on overlapping write)
    let (claim_a, is_err) = parse_tool_payload(&responses[10]);
    assert!(!is_err);
    assert_eq!(claim_a["decision"], json!("independent"));
    assert_eq!(claim_a["intent"]["fencing_token"], json!(1));

    let (claim_b, is_err) = parse_tool_payload(&responses[11]);
    assert!(!is_err);
    assert_eq!(claim_b["decision"], json!("serialize"));
    assert_eq!(claim_b["conflicts"], json!(["intent-1"]));
    assert_eq!(claim_b["intent"]["fencing_token"], json!(2));

    // 13 & 14: pr_upsert & pr_inspect
    let (pr_created, is_err) = parse_tool_payload(&responses[12]);
    assert!(!is_err);
    assert_eq!(pr_created["number"], json!(1));
    assert_eq!(pr_created["linked_issue"], json!(1));

    let (pr_inspected, is_err) = parse_tool_payload(&responses[13]);
    assert!(!is_err);
    assert_eq!(
        pr_inspected["pr"]["title"],
        json!("feat(mcp): phase-scoped server")
    );

    // 15 & 16: CHANGES_REQUESTED blocks pr_integrate
    let (reviewed_cr, is_err) = parse_tool_payload(&responses[14]);
    assert!(!is_err);
    assert_eq!(
        reviewed_cr["reviews"][0]["decision"],
        json!("CHANGES_REQUESTED")
    );

    let (blocked_merge, is_err) = parse_tool_payload(&responses[15]);
    assert!(is_err, "merge should fail when changes are requested");
    assert!(
        blocked_merge["error"]
            .as_str()
            .unwrap()
            .contains("changes requested")
    );

    // 17 & 18: APPROVED allows pr_integrate merge
    let (reviewed_ok, is_err) = parse_tool_payload(&responses[16]);
    assert!(!is_err);
    assert_eq!(reviewed_ok["reviews"][1]["decision"], json!("APPROVED"));

    let (merged_pr, is_err) = parse_tool_payload(&responses[17]);
    assert!(!is_err);
    assert_eq!(merged_pr["state"], json!("MERGED"));

    // Verify Git plumbing stored refs cleanly without polluting `main` commit history.
    assert!(repo.rev_parse_opt("refs/agh/issues/1").is_some());
    assert!(repo.rev_parse_opt("refs/agh/prs/1").is_some());
    assert!(repo.rev_parse_opt("refs/agh/intents/intent-1").is_some());
    let log = repo.run(&["log", "--oneline"]).expect("git log");
    assert_eq!(log.lines().count(), 1);
}

#[test]
fn handles_parse_error_and_unknown_method() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::All);

    let bad_json = server.handle_line("{not valid json").expect("error frame");
    let resp: JsonRpcResponse = serde_json::from_str(&bad_json).expect("parse");
    assert_eq!(resp.error.as_ref().unwrap().code, -32700);

    let unknown = server
        .handle_line(r#"{"jsonrpc":"2.0","id":99,"method":"nonexistent/method"}"#)
        .expect("error frame");
    let resp: JsonRpcResponse = serde_json::from_str(&unknown).expect("parse");
    assert_eq!(resp.error.as_ref().unwrap().code, -32601);
}
