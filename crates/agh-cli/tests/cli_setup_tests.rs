use agh_core::hooks::HooksConfig;
use serde_json::{Value, json};
use std::process::Command;
use tempfile::TempDir;

fn agh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_agh")
}

fn run_agh_setup(args: &[&str]) -> String {
    let tmp = TempDir::new().expect("create non-git temp dir");
    let out = Command::new(agh_bin())
        .current_dir(tmp.path())
        .arg("setup")
        .args(args)
        .output()
        .expect("run agh setup");
    assert!(
        out.status.success(),
        "agh setup {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn setup_claude_code_prints_ready_to_paste_command() {
    let out = run_agh_setup(&["--client", "claude-code", "--role", "coding"]);
    assert_eq!(
        out.trim(),
        "claude mcp add agh -- agh mcp serve --role coding"
    );

    let custom = run_agh_setup(&[
        "--client",
        "claude-code",
        "--role",
        "review",
        "--bin",
        "/usr/local/bin/agh",
    ]);
    assert_eq!(
        custom.trim(),
        "claude mcp add agh -- /usr/local/bin/agh mcp serve --role review"
    );
}

#[test]
fn setup_cursor_prints_mcp_servers_json() {
    let out = run_agh_setup(&["--client", "cursor"]);
    let parsed: Value = serde_json::from_str(&out).expect("valid cursor mcp.json");
    assert_eq!(parsed["mcpServers"]["agh"]["command"], json!("agh"));
    assert_eq!(
        parsed["mcpServers"]["agh"]["args"],
        json!(["mcp", "serve", "--role", "all"])
    );
}

#[test]
fn setup_codex_prints_config_toml_block() {
    let out = run_agh_setup(&["--client", "codex", "--role", "triage"]);
    assert!(
        out.contains("[mcp_servers.agh]"),
        "missing [mcp_servers.agh] header:\n{out}"
    );
    assert!(
        out.contains("command = \"agh\""),
        "missing command entry:\n{out}"
    );
    assert!(
        out.contains("args = [\"mcp\", \"serve\", \"--role\", \"triage\"]"),
        "missing args entry:\n{out}"
    );
}

#[test]
fn setup_gemini_prints_settings_json_block() {
    let out = run_agh_setup(&["--client", "gemini", "--role", "review"]);
    let parsed: Value = serde_json::from_str(&out).expect("valid gemini settings.json");
    assert_eq!(parsed["mcpServers"]["agh"]["command"], json!("agh"));
    assert_eq!(
        parsed["mcpServers"]["agh"]["args"],
        json!(["mcp", "serve", "--role", "review"])
    );
}

#[test]
fn setup_mcp_json_prints_generic_mcp_config_with_custom_bin() {
    let out = run_agh_setup(&[
        "--client",
        "mcp-json",
        "--role",
        "coding",
        "--bin",
        "/opt/agh/bin/agh",
    ]);
    let parsed: Value = serde_json::from_str(&out).expect("valid generic mcp-json");
    assert_eq!(
        parsed,
        json!({
            "mcpServers": {
                "agh": {
                    "command": "/opt/agh/bin/agh",
                    "args": ["mcp", "serve", "--role", "coding"]
                }
            }
        })
    );
}

#[test]
fn setup_hooks_example_prints_valid_hooks_toml_template() {
    let out = run_agh_setup(&["--hooks-example"]);
    assert!(out.contains("max_rounds = 3"));
    assert!(out.contains("[[on_pr_opened]]"));
    assert!(out.contains("[[on_review_submitted]]"));

    let parsed = HooksConfig::parse_toml(&out).expect("hooks-example must parse as HooksConfig");
    assert_eq!(parsed.max_rounds, 3);
    assert!(
        !parsed.on_pr_opened.is_empty(),
        "expected sample on_pr_opened hook"
    );
    assert!(
        !parsed.on_review_submitted.is_empty(),
        "expected sample on_review_submitted hook"
    );
}

#[test]
fn setup_rejects_missing_or_conflicting_mode_flags() {
    let tmp = TempDir::new().expect("create temp dir");

    let empty = Command::new(agh_bin())
        .current_dir(tmp.path())
        .arg("setup")
        .output()
        .expect("run bare agh setup");
    assert!(
        !empty.status.success(),
        "bare agh setup without --client or --hooks-example must fail"
    );

    let conflict = Command::new(agh_bin())
        .current_dir(tmp.path())
        .args(["setup", "--client", "cursor", "--hooks-example"])
        .output()
        .expect("run conflicting agh setup");
    assert!(
        !conflict.status.success(),
        "combining --client and --hooks-example must fail"
    );
}
