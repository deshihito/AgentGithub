use agh_core::git_exec::init_test_repo;
use agh_mcp::server::{
    AgentPhase, JsonRpcResponse, MAX_STDIO_LINE_BYTES, MCP_PROTOCOL_VERSION, McpServer,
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
fn h4_blocks_phase_escalation_from_pinned_triage_server() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::Triage);

    // Attempt to escalate from pinned Triage phase to All via initialize.
    let escalate_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "phase": "all"
        }
    })
    .to_string();
    let raw = server.handle_line(&escalate_req).expect("response");
    let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse response");
    let err = resp.error.expect("expected escalation error");
    assert_eq!(err.code, -32602);
    assert_eq!(server.phase(), AgentPhase::Triage);

    // Omitting phase or specifying the same pinned phase succeeds.
    let valid_init = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "phase": "triage"
        }
    })
    .to_string();
    let raw = server.handle_line(&valid_init).expect("response");
    let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse response");
    assert!(resp.error.is_none(), "same phase initialize should succeed");

    // tools/list must still only expose triage tools.
    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/list"
    })
    .to_string();
    let raw = server.handle_line(&list_req).expect("response");
    let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse response");
    assert!(resp.error.is_none());
    let tools = resp.result.as_ref().unwrap()["tools"]
        .as_array()
        .expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, vec!["issue_list", "issue_get", "issue_mutate"]);
}

#[test]
fn h4_allows_initial_narrowing_from_all_but_blocks_re_escalation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::All);

    // First initialize may narrow All -> Triage.
    let narrow_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "initializationOptions": { "phase": "triage" }
        }
    })
    .to_string();
    let raw = server.handle_line(&narrow_req).expect("response");
    let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse response");
    assert!(resp.error.is_none());
    assert_eq!(server.phase(), AgentPhase::Triage);

    // Subsequent initialize cannot widen back to All or switch to Coding.
    let widen_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": { "phase": "all" }
    })
    .to_string();
    let raw = server.handle_line(&widen_req).expect("response");
    let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse response");
    assert_eq!(resp.error.expect("expected error").code, -32602);
    assert_eq!(server.phase(), AgentPhase::Triage);
}

#[test]
fn m1_rejects_oversized_stdio_line_and_continues_serving() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::All);

    let mut input = Vec::with_capacity(MAX_STDIO_LINE_BYTES + 512);
    input.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{"pad":""#);
    input.resize(MAX_STDIO_LINE_BYTES + 256, b'a');
    input.extend_from_slice(b"\"}}\n");
    let valid_ping = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "ping"
    })
    .to_string();
    input.extend_from_slice(valid_ping.as_bytes());
    input.push(b'\n');

    let mut out_buf = Vec::new();
    server
        .serve_stdio(Cursor::new(input), &mut out_buf)
        .expect("serve_stdio should handle oversized line gracefully");

    let out_str = String::from_utf8(out_buf).expect("utf8 output");
    let responses: Vec<JsonRpcResponse> = out_str
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid jsonrpc response"))
        .collect();
    assert_eq!(responses.len(), 2);

    let err = responses[0]
        .error
        .as_ref()
        .expect("oversized line must yield error");
    assert_eq!(err.code, -32600);
    assert!(err.message.contains("maximum size"));

    assert_eq!(responses[1].id, json!(2));
    assert!(responses[1].error.is_none());
    assert_eq!(responses[1].result.as_ref().unwrap(), &json!({}));
}

#[test]
fn m4_pr_upsert_rejects_zero_and_u64_max_numbers() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::All);

    for bad_number in [0u64, u64::MAX] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "pr_upsert",
                "arguments": {
                    "number": bad_number,
                    "title": "bad pr number",
                    "head": "feat/test",
                    "base": "main"
                }
            }
        })
        .to_string();
        let raw = server.handle_line(&req).expect("response");
        let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse response");
        let err = resp
            .error
            .unwrap_or_else(|| panic!("expected error for PR number {bad_number}"));
        assert_eq!(err.code, -32602);
    }
}

#[test]
fn l1_workspace_claim_normalizes_paths_and_detects_equivalent_overlaps() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::All);

    // Agent A claims `src/lib.rs`.
    let claim_a = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "workspace_claim",
            "arguments": {
                "owner": "agent-a",
                "task": "edit lib",
                "paths": ["src/lib.rs"],
                "mode": "write"
            }
        }
    })
    .to_string();
    let raw_a = server.handle_line(&claim_a).expect("response");
    let resp_a: JsonRpcResponse = serde_json::from_str(&raw_a).expect("parse");
    let (payload_a, is_err_a) = parse_tool_payload(&resp_a);
    assert!(!is_err_a);
    assert_eq!(payload_a["decision"], json!("independent"));

    // Agent B claims `././src//lib.rs` -> must normalize to `src/lib.rs` and serialize.
    let claim_b = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "workspace_claim",
            "arguments": {
                "owner": "agent-b",
                "task": "overlapping edit",
                "paths": ["././src//lib.rs"],
                "mode": "write"
            }
        }
    })
    .to_string();
    let raw_b = server.handle_line(&claim_b).expect("response");
    let resp_b: JsonRpcResponse = serde_json::from_str(&raw_b).expect("parse");
    let (payload_b, is_err_b) = parse_tool_payload(&resp_b);
    assert!(!is_err_b);
    assert_eq!(payload_b["decision"], json!("serialize"));
    assert_eq!(payload_b["conflicts"], json!(["intent-1"]));
    assert_eq!(
        payload_b["intent"]["committed_ops"][0]["resource"]["path"],
        json!("src/lib.rs")
    );

    // Reject NUL, absolute paths, and escaping `..`.
    for bad_path in [
        "/etc/passwd",
        "../outside.rs",
        "src/../../outside.rs",
        "src/\0lib.rs",
    ] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "workspace_claim",
                "arguments": {
                    "owner": "agent-c",
                    "task": "invalid path",
                    "paths": [bad_path],
                    "mode": "write"
                }
            }
        })
        .to_string();
        let raw = server.handle_line(&req).expect("response");
        let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse");
        assert_eq!(
            resp.error
                .unwrap_or_else(|| panic!("expected error for path {bad_path:?}"))
                .code,
            -32602
        );
    }
}

#[test]
fn h2_pr_upsert_rejects_option_injection_branch_names() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let mut server = McpServer::new(repo, AgentPhase::All);

    for (base, head) in [
        ("--output=/tmp/evil", "feat/ok"),
        ("main", "-n"),
        ("main\n--evil", "feat/ok"),
        ("main", "feat/\0bad"),
    ] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "pr_upsert",
                "arguments": {
                    "title": "inject test",
                    "base": base,
                    "head": head
                }
            }
        })
        .to_string();
        let raw = server.handle_line(&req).expect("response");
        let resp: JsonRpcResponse = serde_json::from_str(&raw).expect("parse");
        assert_eq!(resp.error.expect("expected invalid params").code, -32602);
    }
}
