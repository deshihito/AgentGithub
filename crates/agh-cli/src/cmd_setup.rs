//! Client MCP configuration and lifecycle hooks template generator (`agh setup`).

use crate::McpRole;
use agh_core::{AghError, Result};
use agh_mcp::server::AgentPhase;
use clap::{Args, ValueEnum};
use serde_json::json;

/// Supported AI coding clients and MCP output formats for `agh setup --client`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SetupClient {
    /// Claude Code CLI (`claude mcp add agh -- ...`).
    #[value(name = "claude-code")]
    ClaudeCode,
    /// Cursor IDE (`.cursor/mcp.json`).
    #[value(name = "cursor")]
    Cursor,
    /// OpenAI Codex CLI (`.codex/config.toml`).
    #[value(name = "codex")]
    Codex,
    /// Gemini CLI (`.gemini/settings.json`).
    #[value(name = "gemini")]
    Gemini,
    /// Generic `mcpServers` JSON configuration block.
    #[value(name = "mcp-json")]
    McpJson,
}

/// Arguments for `agh setup`.
#[derive(Debug, Clone, Args)]
pub struct SetupArgs {
    /// Target AI coding agent client or configuration format.
    #[arg(
        long,
        value_enum,
        conflicts_with = "hooks_example",
        required_unless_present = "hooks_example"
    )]
    pub client: Option<SetupClient>,

    /// Agent execution phase controlling exposed MCP primitives (`<= 1,500` tokens).
    #[arg(long, value_enum, default_value_t = McpRole::All)]
    pub role: McpRole,

    /// Executable name or path for the `agh` binary in generated MCP configs.
    #[arg(long, default_value = "agh")]
    pub bin: String,

    /// Print a ready-to-save `.git/agh/hooks.toml` lifecycle hook template.
    #[arg(long, default_value_t = false)]
    pub hooks_example: bool,
}

const HOOKS_EXAMPLE_TEMPLATE: &str = r#"# Save to .git/agh/hooks.toml
# Maximum rounds allowed per (event, entity_id) before tripping the circuit breaker.
max_rounds = 3

[[on_pr_opened]]
name = "replay-conflict-check"
command = "agh"
args = ["verify", "replay-all", "--base", "main"]
mode = "sync"
timeout_secs = 60

[[on_review_submitted]]
name = "log-review-round"
command = "echo \"Review submitted for ${AGH_ENTITY_ID} (round ${AGH_HOOK_ROUND}/${AGH_HOOK_MAX_ROUNDS})\""
mode = "sync"
timeout_secs = 30
"#;

/// Render the requested setup snippet or hooks template.
pub fn run_setup(args: &SetupArgs) -> Result<String> {
    if args.hooks_example {
        return Ok(HOOKS_EXAMPLE_TEMPLATE.trim_end().to_string());
    }

    let client = args.client.ok_or_else(|| {
        AghError::InvalidArgument(
            "either --client <claude-code|cursor|codex|gemini|mcp-json> or --hooks-example is required"
                .to_string(),
        )
    })?;

    let bin = args.bin.trim();
    if bin.is_empty() {
        return Err(AghError::InvalidArgument(
            "--bin path cannot be empty".to_string(),
        ));
    }

    let role_str = AgentPhase::from(args.role).as_str();

    match client {
        SetupClient::ClaudeCode => Ok(format!(
            "claude mcp add agh -- {bin} mcp serve --role {role_str}"
        )),
        SetupClient::Cursor | SetupClient::Gemini | SetupClient::McpJson => {
            let payload = json!({
                "mcpServers": {
                    "agh": {
                        "command": bin,
                        "args": ["mcp", "serve", "--role", role_str]
                    }
                }
            });
            Ok(serde_json::to_string_pretty(&payload)?)
        }
        SetupClient::Codex => {
            let escaped_bin = serde_json::to_string(bin)?;
            let escaped_role = serde_json::to_string(role_str)?;
            Ok(format!(
                "[mcp_servers.agh]\ncommand = {escaped_bin}\nargs = [\"mcp\", \"serve\", \"--role\", {escaped_role}]"
            ))
        }
    }
}
