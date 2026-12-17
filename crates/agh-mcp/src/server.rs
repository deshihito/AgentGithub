//! Phase-scoped token-efficient MCP stdio server (`<= 1,500` tokens) — Phase 2-1 (#10).

use agh_core::hooks::{HookEngine, HookEvent, HookOutcome, HookRunResult};
use agh_core::types::{
    AccessMode, AdmissionDecision, ChangeIntent, Comment, Issue, IssueState, PrReview, PrState,
    PullRequest, ResourceRef, ReviewDecision, ScopeOperation, now_unix_secs,
};
use agh_core::{AghError, GitRepo};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::str::FromStr;

/// MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// Server name advertised during `initialize`.
pub const SERVER_NAME: &str = "agh-mcp";
/// Server version advertised during `initialize`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Hard upper bound on total schema tokens across all exposed tools.
pub const MAX_SCHEMA_TOKENS: usize = 1500;
/// Maximum accepted byte length for a single newline-delimited JSON-RPC stdio frame (4 MiB).
pub const MAX_STDIO_LINE_BYTES: usize = 4 * 1024 * 1024;

const JSONRPC_VERSION: &str = "2.0";
const ERR_PARSE: i32 = -32700;
const ERR_INVALID_REQUEST: i32 = -32600;
const ERR_METHOD_NOT_FOUND: i32 = -32601;
const ERR_INVALID_PARAMS: i32 = -32602;

const ISSUES_REF_PREFIX: &str = "refs/agh/issues/";
const PRS_REF_PREFIX: &str = "refs/agh/prs/";
const INTENTS_REF_PREFIX: &str = "refs/agh/intents/";
const DEFAULT_LEASE_SECS: u64 = 1800;

/// Agent execution phase controlling which MCP primitives are exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    Triage,
    Coding,
    Review,
    #[default]
    All,
}

impl AgentPhase {
    /// Canonical tool names exposed in this phase (at most 8 primitives total).
    pub fn tool_names(self) -> &'static [&'static str] {
        match self {
            Self::Triage => &["issue_list", "issue_get", "issue_mutate"],
            Self::Coding => &["issue_get", "workspace_claim", "pr_upsert", "pr_inspect"],
            Self::Review => &["issue_get", "pr_inspect", "pr_review", "pr_integrate"],
            Self::All => &[
                "issue_list",
                "issue_get",
                "issue_mutate",
                "workspace_claim",
                "pr_upsert",
                "pr_inspect",
                "pr_review",
                "pr_integrate",
            ],
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Triage => "triage",
            Self::Coding => "coding",
            Self::Review => "review",
            Self::All => "all",
        }
    }
}

impl FromStr for AgentPhase {
    type Err = AghError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "triage" => Ok(Self::Triage),
            "coding" => Ok(Self::Coding),
            "review" => Ok(Self::Review),
            "all" => Ok(Self::All),
            other => Err(AghError::InvalidArgument(format!(
                "unknown agent phase: {other}"
            ))),
        }
    }
}

/// Compact MCP tool specification returned by `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Conservative token estimator (~3.5 chars/token upper bound) for a toolset schema.
pub fn estimate_schema_tokens(tools: &[ToolSpec]) -> usize {
    let serialized = serde_json::to_string(tools).unwrap_or_default();
    let char_count = serialized.chars().count();
    (char_count * 2).div_ceil(7)
}

/// JSON-RPC 2.0 incoming request or notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 outgoing response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Phase-scoped, token-efficient MCP server backed by a local [`GitRepo`].
#[derive(Debug, Clone)]
pub struct McpServer {
    repo: GitRepo,
    phase: AgentPhase,
    initialized: bool,
}

impl McpServer {
    /// Create a new MCP server bound to `repo` and scoped to `phase`.
    pub fn new(repo: GitRepo, phase: AgentPhase) -> Self {
        Self {
            repo,
            phase,
            initialized: false,
        }
    }

    pub fn repo(&self) -> &GitRepo {
        &self.repo
    }

    pub fn phase(&self) -> AgentPhase {
        self.phase
    }

    pub fn set_phase(&mut self, phase: AgentPhase) {
        self.phase = phase;
    }

    /// Return the compact tool specifications enabled for the server's active phase.
    pub fn tools(&self) -> Vec<ToolSpec> {
        Self::tools_for_phase(self.phase)
    }

    /// Return the compact tool specifications for a given [`AgentPhase`].
    pub fn tools_for_phase(phase: AgentPhase) -> Vec<ToolSpec> {
        phase
            .tool_names()
            .iter()
            .filter_map(|name| build_tool_spec(name))
            .collect()
    }

    /// Process a single parsed JSON-RPC 2.0 request.
    /// Returns `None` for notifications (requests without an `id`).
    pub fn handle_request(&mut self, req: &JsonRpcRequest) -> Option<JsonRpcResponse> {
        let Some(id) = req.id.clone() else {
            // JSON-RPC notifications (e.g. `notifications/initialized`) require no response.
            return None;
        };

        if req.jsonrpc != JSONRPC_VERSION {
            return Some(JsonRpcResponse::err(
                id,
                ERR_INVALID_REQUEST,
                "invalid jsonrpc version",
            ));
        }

        let response = match req.method.as_str() {
            "initialize" => self.handle_initialize(id, req.params.as_ref()),
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => self.handle_tools_list(id, req.params.as_ref()),
            "tools/call" => self.handle_tools_call(id, req.params.as_ref()),
            other => {
                JsonRpcResponse::err(id, ERR_METHOD_NOT_FOUND, format!("unknown method: {other}"))
            }
        };
        Some(response)
    }

    /// Parse and handle a single newline-delimited JSON-RPC frame.
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let resp = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) => self.handle_request(&req)?,
            Err(err) => JsonRpcResponse::err(Value::Null, ERR_PARSE, format!("parse error: {err}")),
        };
        serde_json::to_string(&resp).ok()
    }

    /// Run a synchronous newline-delimited JSON-RPC 2.0 stdio loop until EOF.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> std::io::Result<()> {
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let read = reader
                .by_ref()
                .take(MAX_STDIO_LINE_BYTES as u64 + 1)
                .read_until(b'\n', &mut buf)?;
            if read == 0 {
                break;
            }
            if buf.len() > MAX_STDIO_LINE_BYTES {
                if !buf.ends_with(b"\n") {
                    loop {
                        let available = reader.fill_buf()?;
                        if available.is_empty() {
                            break;
                        }
                        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                            reader.consume(pos + 1);
                            break;
                        }
                        let len = available.len();
                        reader.consume(len);
                    }
                }
                let resp = JsonRpcResponse::err(
                    Value::Null,
                    ERR_INVALID_REQUEST,
                    "request line exceeds maximum size",
                );
                if let Ok(out) = serde_json::to_string(&resp) {
                    writeln!(writer, "{out}")?;
                    writer.flush()?;
                }
                continue;
            }
            let line = match std::str::from_utf8(&buf) {
                Ok(s) => s,
                Err(_) => {
                    let resp = JsonRpcResponse::err(
                        Value::Null,
                        ERR_PARSE,
                        "invalid UTF-8 in request line",
                    );
                    if let Ok(out) = serde_json::to_string(&resp) {
                        writeln!(writer, "{out}")?;
                        writer.flush()?;
                    }
                    continue;
                }
            };
            if let Some(out) = self.handle_line(line) {
                writeln!(writer, "{out}")?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    fn handle_initialize(&mut self, id: Value, params: Option<&Value>) -> JsonRpcResponse {
        if let Some(phase_str) = params
            .and_then(|p| {
                p.get("phase").or_else(|| {
                    p.get("initializationOptions")
                        .and_then(|opts| opts.get("phase"))
                })
            })
            .and_then(Value::as_str)
        {
            let requested_phase = match AgentPhase::from_str(phase_str) {
                Ok(phase) => phase,
                Err(err) => return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, err.to_string()),
            };
            if requested_phase != self.phase {
                if !self.initialized && self.phase == AgentPhase::All {
                    self.phase = requested_phase;
                } else {
                    return JsonRpcResponse::err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!(
                            "cannot change server phase from '{}' to '{}'",
                            self.phase.as_str(),
                            requested_phase.as_str()
                        ),
                    );
                }
            }
        }
        self.initialized = true;

        JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                }
            }),
        )
    }

    fn handle_tools_list(&self, id: Value, params: Option<&Value>) -> JsonRpcResponse {
        let phase = match params.and_then(|p| p.get("phase")).and_then(Value::as_str) {
            Some(s) => match AgentPhase::from_str(s) {
                Ok(p) => {
                    if self.phase != AgentPhase::All && p != self.phase {
                        return JsonRpcResponse::err(
                            id,
                            ERR_INVALID_PARAMS,
                            format!(
                                "cannot list tools for phase '{}' while server is pinned to '{}'",
                                p.as_str(),
                                self.phase.as_str()
                            ),
                        );
                    }
                    p
                }
                Err(err) => return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, err.to_string()),
            },
            None => self.phase,
        };

        let tools = Self::tools_for_phase(phase);
        JsonRpcResponse::ok(id, json!({ "tools": tools }))
    }

    fn handle_tools_call(&self, id: Value, params: Option<&Value>) -> JsonRpcResponse {
        let Some(params_obj) = params.and_then(Value::as_object) else {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing params object");
        };
        let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing tool name");
        };

        if !self.phase.tool_names().contains(&name) {
            return JsonRpcResponse::err(
                id,
                ERR_INVALID_PARAMS,
                format!(
                    "tool '{name}' is not available in phase '{}'",
                    self.phase.as_str()
                ),
            );
        }

        let args = params_obj
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "arguments must be an object");
        }

        let outcome = match name {
            "issue_list" => self.tool_issue_list(&args),
            "issue_get" => self.tool_issue_get(&args),
            "issue_mutate" => self.tool_issue_mutate(&args),
            "workspace_claim" => self.tool_workspace_claim(&args),
            "pr_upsert" => self.tool_pr_upsert(&args),
            "pr_inspect" => self.tool_pr_inspect(&args),
            "pr_review" => self.tool_pr_review(&args),
            "pr_integrate" => self.tool_pr_integrate(&args),
            _ => {
                return JsonRpcResponse::err(
                    id,
                    ERR_INVALID_PARAMS,
                    format!("unknown tool: {name}"),
                );
            }
        };

        match outcome {
            Ok(payload) => JsonRpcResponse::ok(id, tool_text_result(&payload, false)),
            Err(AghError::InvalidArgument(msg)) => {
                JsonRpcResponse::err(id, ERR_INVALID_PARAMS, msg)
            }
            Err(err) => JsonRpcResponse::ok(
                id,
                tool_text_result(&json!({ "error": err.to_string() }), true),
            ),
        }
    }

    // -------------------------------------------------------------------------
    // Tool handlers backed by GitRepo (`refs/agh/issues/*`, `refs/agh/prs/*`,
    // `refs/agh/intents/*`)
    // -------------------------------------------------------------------------

    fn tool_issue_list(&self, args: &Value) -> Result<Value, AghError> {
        let state_filter = args
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("OPEN")
            .to_ascii_uppercase();
        let label_filter = args.get("label").and_then(Value::as_str);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX));

        let mut issues = self.load_all_issues()?;
        issues.retain(|issue| {
            let state_ok = match state_filter.as_str() {
                "OPEN" => issue.state == IssueState::Open,
                "CLOSED" => issue.state == IssueState::Closed,
                "ALL" => true,
                _ => false,
            };
            let label_ok = label_filter
                .map(|lbl| issue.labels.iter().any(|l| l == lbl))
                .unwrap_or(true);
            state_ok && label_ok
        });
        issues.sort_by_key(|i| i.number);
        if let Some(max) = limit {
            issues.truncate(max);
        }

        let compact: Vec<Value> = issues
            .into_iter()
            .map(|i| {
                json!({
                    "number": i.number,
                    "title": i.title,
                    "state": i.state,
                    "author": i.author,
                    "labels": i.labels,
                    "updated_at": i.updated_at,
                })
            })
            .collect();

        Ok(json!({ "issues": compact }))
    }

    fn tool_issue_get(&self, args: &Value) -> Result<Value, AghError> {
        let number = require_u64(args, "number")?;
        let issue = self.load_issue(number)?;
        Ok(serde_json::to_value(issue)?)
    }

    fn tool_issue_mutate(&self, args: &Value) -> Result<Value, AghError> {
        let action = require_str(args, "action")?;
        let now = now_unix_secs();

        match action {
            "create" => {
                let title = require_str(args, "title")?.to_string();
                let body = opt_str(args, "body").unwrap_or("").to_string();
                let author = opt_str(args, "author").unwrap_or("agent").to_string();
                let labels = opt_string_vec(args, "labels");
                let number = self.next_ref_number(ISSUES_REF_PREFIX)?;
                let issue = Issue {
                    number,
                    title,
                    body,
                    state: IssueState::Open,
                    author,
                    labels,
                    assignees: Vec::new(),
                    comments: Vec::new(),
                    upstream_number: None,
                    created_at: now,
                    updated_at: now,
                };
                self.save_issue(&issue, None, "issue: create")?;
                self.dispatch_hooks(
                    HookEvent::OnIssueCreated,
                    &format!("issue-{}", issue.number),
                    [
                        ("AGH_ISSUE_NUMBER", issue.number.to_string()),
                        ("AGH_ISSUE_TITLE", issue.title.clone()),
                    ],
                )?;
                Ok(serde_json::to_value(issue)?)
            }
            "update" => {
                let number = require_u64(args, "number")?;
                let (mut issue, old_oid) = self.load_issue_with_oid(number)?;
                if let Some(title) = opt_str(args, "title") {
                    issue.title = title.to_string();
                }
                if let Some(body) = opt_str(args, "body") {
                    issue.body = body.to_string();
                }
                if args.get("labels").is_some() {
                    issue.labels = opt_string_vec(args, "labels");
                }
                issue.updated_at = now;
                self.save_issue(&issue, Some(&old_oid), "issue: update")?;
                Ok(serde_json::to_value(issue)?)
            }
            "comment" => {
                let number = require_u64(args, "number")?;
                let body = require_str(args, "body")?.to_string();
                let author = opt_str(args, "author").unwrap_or("agent").to_string();
                let (mut issue, old_oid) = self.load_issue_with_oid(number)?;
                let comment_id = issue.comments.len() as u64 + 1;
                issue.comments.push(Comment {
                    id: comment_id,
                    author,
                    body,
                    created_at: now,
                    path: None,
                    line: None,
                    resolved: false,
                });
                issue.updated_at = now;
                self.save_issue(&issue, Some(&old_oid), "issue: comment")?;
                Ok(serde_json::to_value(issue)?)
            }
            "close" => {
                let number = require_u64(args, "number")?;
                let (mut issue, old_oid) = self.load_issue_with_oid(number)?;
                issue.state = IssueState::Closed;
                issue.updated_at = now;
                self.save_issue(&issue, Some(&old_oid), "issue: close")?;
                Ok(serde_json::to_value(issue)?)
            }
            "reopen" => {
                let number = require_u64(args, "number")?;
                let (mut issue, old_oid) = self.load_issue_with_oid(number)?;
                issue.state = IssueState::Open;
                issue.updated_at = now;
                self.save_issue(&issue, Some(&old_oid), "issue: reopen")?;
                Ok(serde_json::to_value(issue)?)
            }
            other => Err(AghError::InvalidArgument(format!(
                "unsupported issue_mutate action: {other}"
            ))),
        }
    }

    fn tool_workspace_claim(&self, args: &Value) -> Result<Value, AghError> {
        let owner = require_str(args, "owner")?.to_string();
        let task = require_str(args, "task")?.to_string();
        let raw_paths = require_string_vec(args, "paths")?;
        if raw_paths.is_empty() {
            return Err(AghError::InvalidArgument(
                "paths must contain at least one entry".to_string(),
            ));
        }
        let mut paths = Vec::with_capacity(raw_paths.len());
        for raw_path in &raw_paths {
            let norm = normalize_scope_path(raw_path)?;
            if !paths.contains(&norm) {
                paths.push(norm);
            }
        }

        let mode = match opt_str(args, "mode").unwrap_or("write") {
            "read" => AccessMode::Read,
            "write" => AccessMode::Write,
            "extend" => AccessMode::Extend,
            "delete" => AccessMode::Delete,
            "rename" => AccessMode::Rename,
            other => {
                return Err(AghError::InvalidArgument(format!(
                    "unsupported access mode: {other}"
                )));
            }
        };

        let now = now_unix_secs();
        let existing = self.load_all_intents()?;
        let mut max_token = 0u64;
        let mut conflicts = Vec::new();
        let mut read_overlap = false;

        for intent in &existing {
            max_token = max_token.max(intent.fencing_token);
            if intent.stale || intent.lease_expires_at < now || intent.owner == owner {
                continue;
            }
            for op in &intent.committed_ops {
                if let ResourceRef::File { path } = &op.resource {
                    let existing_norm = normalize_scope_path(path).unwrap_or_else(|_| path.clone());
                    if paths.iter().any(|p| p == &existing_norm) {
                        let mutating = !matches!(mode, AccessMode::Read)
                            || !matches!(op.mode, AccessMode::Read);
                        if mutating {
                            conflicts.push(intent.id.clone());
                        } else {
                            read_overlap = true;
                        }
                    }
                }
            }
        }
        conflicts.sort();
        conflicts.dedup();

        let decision = if !conflicts.is_empty() {
            AdmissionDecision::Serialize
        } else if read_overlap {
            AdmissionDecision::CompatibleOverlap
        } else {
            AdmissionDecision::Independent
        };

        let fencing_token = max_token
            .checked_add(1)
            .ok_or_else(|| AghError::Storage("sequence overflow".to_string()))?;
        let intent_id = format!("intent-{fencing_token}");
        let base_commit = self
            .repo
            .rev_parse_opt("HEAD")
            .unwrap_or_else(|| "0".repeat(40));

        let committed_ops = paths
            .into_iter()
            .map(|path| ScopeOperation {
                mode,
                resource: ResourceRef::File { path },
            })
            .collect();

        let intent = ChangeIntent {
            id: intent_id.clone(),
            owner,
            task,
            base_commit,
            version: 1,
            fencing_token,
            committed_ops,
            contingent_ops: Vec::new(),
            dependencies: Vec::new(),
            stale: false,
            lease_expires_at: now + DEFAULT_LEASE_SECS,
            metadata: BTreeMap::new(),
        };

        self.save_intent(&intent)?;

        Ok(json!({
            "decision": decision,
            "conflicts": conflicts,
            "intent": intent,
        }))
    }

    fn tool_pr_upsert(&self, args: &Value) -> Result<Value, AghError> {
        let title = require_str(args, "title")?.to_string();
        let head_branch = require_str(args, "head")?.to_string();
        let base_branch = opt_str(args, "base").unwrap_or("main").to_string();
        validate_git_ref_arg(&head_branch, "head")?;
        validate_git_ref_arg(&base_branch, "base")?;

        let explicit_number = match args.get("number") {
            Some(v) if !v.is_null() => {
                let n = v.as_u64().ok_or_else(|| {
                    AghError::InvalidArgument("PR number must be a positive integer".to_string())
                })?;
                if n == 0 || n == u64::MAX {
                    return Err(AghError::InvalidArgument(format!(
                        "PR number out of allowed range: {n}"
                    )));
                }
                Some(n)
            }
            _ => None,
        };

        let body = opt_str(args, "body").unwrap_or("").to_string();
        let author = opt_str(args, "author").unwrap_or("agent").to_string();
        let linked_issue = args.get("issue").and_then(Value::as_u64);
        let now = now_unix_secs();

        let base_oid = self.repo.rev_parse_opt(&base_branch);
        let head_oid = self.repo.rev_parse_opt(&head_branch);

        if let Some(number) = explicit_number
            && let Ok((mut pr, old_oid)) = self.load_pr_with_oid(number)
        {
            pr.title = title;
            if args.get("body").is_some() {
                pr.body = body;
            }
            pr.base_branch = base_branch;
            pr.head_branch = head_branch;
            pr.base_oid = base_oid;
            pr.head_oid = head_oid;
            if linked_issue.is_some() {
                pr.linked_issue = linked_issue;
            }
            pr.updated_at = now;
            self.save_pr(&pr, Some(&old_oid), "pr: update")?;
            self.dispatch_hooks(
                HookEvent::OnPrUpdated,
                &format!("pr-{}", pr.number),
                [
                    ("AGH_PR_NUMBER", pr.number.to_string()),
                    ("AGH_PR_BRANCH", pr.head_branch.clone()),
                    ("AGH_BASE_BRANCH", pr.base_branch.clone()),
                ],
            )?;
            return Ok(serde_json::to_value(pr)?);
        }

        let number = match explicit_number {
            Some(n) => n,
            None => self.next_ref_number(PRS_REF_PREFIX)?,
        };

        let pr = PullRequest {
            number,
            title,
            body,
            state: PrState::Open,
            author,
            base_branch,
            head_branch,
            base_oid,
            head_oid,
            worktree_path: None,
            linked_issue,
            labels: Vec::new(),
            reviews: Vec::new(),
            comments: Vec::new(),
            conflict_peers: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.save_pr(&pr, None, "pr: create")?;
        self.dispatch_hooks(
            HookEvent::OnPrOpened,
            &format!("pr-{}", pr.number),
            [
                ("AGH_PR_NUMBER", pr.number.to_string()),
                ("AGH_PR_BRANCH", pr.head_branch.clone()),
                ("AGH_BASE_BRANCH", pr.base_branch.clone()),
            ],
        )?;
        Ok(serde_json::to_value(pr)?)
    }

    fn tool_pr_inspect(&self, args: &Value) -> Result<Value, AghError> {
        let number = require_u64(args, "number")?;
        let include_diff = args
            .get("include_diff")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pr = self.load_pr(number)?;

        let diff_stat = if include_diff {
            let base = pr.base_oid.as_deref().unwrap_or(pr.base_branch.as_str());
            let head = pr.head_oid.as_deref().unwrap_or(pr.head_branch.as_str());
            validate_git_ref_arg(base, "base")?;
            validate_git_ref_arg(head, "head")?;
            let range = format!("{base}..{head}");
            self.repo
                .run(&["diff", "--stat", &range])
                .ok()
                .map(|s| s.trim().to_string())
        } else {
            None
        };

        Ok(json!({
            "pr": pr,
            "diff_stat": diff_stat,
        }))
    }

    fn tool_pr_review(&self, args: &Value) -> Result<Value, AghError> {
        let number = require_u64(args, "number")?;
        let decision = match require_str(args, "decision")? {
            "APPROVED" => ReviewDecision::Approved,
            "CHANGES_REQUESTED" => ReviewDecision::ChangesRequested,
            "COMMENTED" => ReviewDecision::Commented,
            other => {
                return Err(AghError::InvalidArgument(format!(
                    "unsupported review decision: {other}"
                )));
            }
        };
        let body = opt_str(args, "body").unwrap_or("").to_string();
        let author = opt_str(args, "author").unwrap_or("reviewer").to_string();
        let path = opt_str(args, "path").map(ToString::to_string);
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let now = now_unix_secs();

        let (mut pr, old_oid) = self.load_pr_with_oid(number)?;
        let review_id = pr.reviews.len() as u64 + 1;
        let inline_comments = if path.is_some() {
            vec![Comment {
                id: 1,
                author: author.clone(),
                body: body.clone(),
                created_at: now,
                path,
                line,
                resolved: false,
            }]
        } else {
            Vec::new()
        };

        pr.reviews.push(PrReview {
            id: review_id,
            author,
            decision,
            body,
            created_at: now,
            inline_comments,
        });
        pr.updated_at = now;
        self.save_pr(&pr, Some(&old_oid), "pr: review")?;
        self.dispatch_hooks(
            HookEvent::OnReviewSubmitted,
            &format!("pr-{}", pr.number),
            [
                ("AGH_PR_NUMBER", pr.number.to_string()),
                ("AGH_PR_BRANCH", pr.head_branch.clone()),
            ],
        )?;
        Ok(serde_json::to_value(pr)?)
    }

    fn tool_pr_integrate(&self, args: &Value) -> Result<Value, AghError> {
        let number = require_u64(args, "number")?;
        let action = opt_str(args, "action").unwrap_or("merge");
        let now = now_unix_secs();

        let (mut pr, old_oid) = self.load_pr_with_oid(number)?;
        match action {
            "close" => {
                pr.state = PrState::Closed;
                pr.updated_at = now;
                self.save_pr(&pr, Some(&old_oid), "pr: close")?;
                Ok(serde_json::to_value(pr)?)
            }
            "merge" => {
                if pr.state != PrState::Open {
                    return Err(AghError::VerificationFailed(format!(
                        "PR #{number} is not open"
                    )));
                }
                if let Some(last) = pr.reviews.last()
                    && last.decision == ReviewDecision::ChangesRequested
                {
                    return Err(AghError::VerificationFailed(format!(
                        "PR #{number} has unresolved changes requested"
                    )));
                }
                let base_ref = self
                    .repo
                    .rev_parse_opt(&pr.base_branch)
                    .map(|_| pr.base_branch.as_str())
                    .or(pr.base_oid.as_deref());
                let head_ref = self
                    .repo
                    .rev_parse_opt(&pr.head_branch)
                    .map(|_| pr.head_branch.as_str())
                    .or(pr.head_oid.as_deref());

                if let (Some(base), Some(head)) = (base_ref, head_ref) {
                    // Phase 3-3: Headless merge-tree conflict replay (fail-closed).
                    let replay = agh_verify::replay::replay_pair(&self.repo, base, head)?;
                    if !replay.clean {
                        let files = if replay.conflicted_files.is_empty() {
                            "unknown files".to_string()
                        } else {
                            replay.conflicted_files.join(", ")
                        };
                        return Err(AghError::VerificationFailed(format!(
                            "PR #{number} has merge conflicts between {base} and {head} in: {files}"
                        )));
                    }

                    // Phase 4: Clean-room hidden verification gate (fail-closed when suite registered).
                    if self
                        .repo
                        .rev_parse_opt(agh_verify::harness::VERIFY_SUITE_REF)
                        .is_some()
                    {
                        let gate = agh_verify::harness::run_cleanroom_gate(&self.repo, base, head)?;
                        if !gate.passed {
                            let failed_commands: Vec<&str> = gate
                                .command_results
                                .iter()
                                .filter(|r| !r.passed)
                                .map(|r| r.name.as_str())
                                .collect();
                            let failed_list = if failed_commands.is_empty() {
                                "none".to_string()
                            } else {
                                failed_commands.join(", ")
                            };
                            return Err(AghError::VerificationFailed(format!(
                                "PR #{number} failed clean-room verification gate (failed_commands: [{failed_list}]): {}",
                                gate.redacted_summary
                            )));
                        }
                    }
                } else if self
                    .repo
                    .rev_parse_opt(agh_verify::harness::VERIFY_SUITE_REF)
                    .is_some()
                {
                    return Err(AghError::VerificationFailed(format!(
                        "PR #{number} cannot run clean-room verification gate: base '{}' or head '{}' ref does not exist",
                        pr.base_branch, pr.head_branch
                    )));
                }
                pr.state = PrState::Merged;
                pr.updated_at = now;
                self.save_pr(&pr, Some(&old_oid), "pr: merge")?;
                Ok(serde_json::to_value(pr)?)
            }
            other => Err(AghError::InvalidArgument(format!(
                "unsupported pr_integrate action: {other}"
            ))),
        }
    }

    // -------------------------------------------------------------------------
    // Local hook engine helper
    // -------------------------------------------------------------------------

    fn dispatch_hooks<K, V, I>(
        &self,
        event: HookEvent,
        entity_id: &str,
        env_vars: I,
    ) -> Result<(), AghError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let outcome =
            HookEngine::load_from_repo(&self.repo)?.dispatch(event, entity_id, env_vars)?;
        match outcome {
            HookOutcome::NoHooks => Ok(()),
            HookOutcome::EscalatedToHuman {
                entity_id,
                rounds,
                max_rounds,
            } => Err(AghError::VerificationFailed(format!(
                "hook circuit breaker tripped for '{}' on '{}' (round {} > max_rounds {}): escalated to human",
                event.as_str(),
                entity_id,
                rounds,
                max_rounds
            ))),
            HookOutcome::Executed { results, .. } => {
                for res in results {
                    if let HookRunResult::Sync(sync_res) = res
                        && !sync_res.success
                    {
                        return Err(AghError::VerificationFailed(format!(
                            "sync hook failed (exit {:?}): {}",
                            sync_res.exit_code,
                            sync_res.stderr.trim()
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    // -------------------------------------------------------------------------
    // Git object persistence helpers
    // -------------------------------------------------------------------------

    fn next_ref_number(&self, prefix: &str) -> Result<u64, AghError> {
        let refs = self.repo.list_refs(prefix)?;
        let max_num = refs
            .iter()
            .filter_map(|(name, _)| name.strip_prefix(prefix))
            .filter_map(|suffix| suffix.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        max_num
            .checked_add(1)
            .ok_or_else(|| AghError::Storage("sequence overflow".to_string()))
    }

    fn load_issue(&self, number: u64) -> Result<Issue, AghError> {
        let (issue, _) = self.load_issue_with_oid(number)?;
        Ok(issue)
    }

    fn load_issue_with_oid(&self, number: u64) -> Result<(Issue, String), AghError> {
        let ref_name = format!("{ISSUES_REF_PREFIX}{number}");
        let oid = self
            .repo
            .rev_parse_opt(&ref_name)
            .ok_or_else(|| AghError::NotFound {
                kind: "issue".to_string(),
                id: number.to_string(),
            })?;
        let bytes = self.repo.cat_file(&format!("{ref_name}:issue.json"))?;
        let issue: Issue = serde_json::from_slice(&bytes)?;
        Ok((issue, oid))
    }

    fn load_all_issues(&self) -> Result<Vec<Issue>, AghError> {
        let refs = self.repo.list_refs(ISSUES_REF_PREFIX)?;
        let mut issues = Vec::with_capacity(refs.len());
        for (ref_name, _) in refs {
            let bytes = self.repo.cat_file(&format!("{ref_name}:issue.json"))?;
            let issue: Issue = serde_json::from_slice(&bytes)?;
            issues.push(issue);
        }
        Ok(issues)
    }

    fn save_issue(
        &self,
        issue: &Issue,
        parent_oid: Option<&str>,
        message: &str,
    ) -> Result<String, AghError> {
        let ref_name = format!("{ISSUES_REF_PREFIX}{}", issue.number);
        let payload = serde_json::to_vec(issue)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self.repo.write_single_file_tree("issue.json", &blob_oid)?;
        let commit_oid = self.repo.commit_tree(&tree_oid, parent_oid, message)?;
        self.repo.update_ref(&ref_name, &commit_oid, parent_oid)?;
        Ok(commit_oid)
    }

    fn load_pr(&self, number: u64) -> Result<PullRequest, AghError> {
        let (pr, _) = self.load_pr_with_oid(number)?;
        Ok(pr)
    }

    fn load_pr_with_oid(&self, number: u64) -> Result<(PullRequest, String), AghError> {
        let ref_name = format!("{PRS_REF_PREFIX}{number}");
        let oid = self
            .repo
            .rev_parse_opt(&ref_name)
            .ok_or_else(|| AghError::NotFound {
                kind: "pr".to_string(),
                id: number.to_string(),
            })?;
        let bytes = self.repo.cat_file(&format!("{ref_name}:pr.json"))?;
        let pr: PullRequest = serde_json::from_slice(&bytes)?;
        Ok((pr, oid))
    }

    fn save_pr(
        &self,
        pr: &PullRequest,
        parent_oid: Option<&str>,
        message: &str,
    ) -> Result<String, AghError> {
        let ref_name = format!("{PRS_REF_PREFIX}{}", pr.number);
        let payload = serde_json::to_vec(pr)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self.repo.write_single_file_tree("pr.json", &blob_oid)?;
        let commit_oid = self.repo.commit_tree(&tree_oid, parent_oid, message)?;
        self.repo.update_ref(&ref_name, &commit_oid, parent_oid)?;
        Ok(commit_oid)
    }

    fn load_all_intents(&self) -> Result<Vec<ChangeIntent>, AghError> {
        let refs = self.repo.list_refs(INTENTS_REF_PREFIX)?;
        let mut intents = Vec::with_capacity(refs.len());
        for (ref_name, _) in refs {
            let bytes = self.repo.cat_file(&format!("{ref_name}:intent.json"))?;
            let intent: ChangeIntent = serde_json::from_slice(&bytes)?;
            intents.push(intent);
        }
        Ok(intents)
    }

    fn save_intent(&self, intent: &ChangeIntent) -> Result<String, AghError> {
        let ref_name = format!("{INTENTS_REF_PREFIX}{}", intent.id);
        let payload = serde_json::to_vec(intent)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self.repo.write_single_file_tree("intent.json", &blob_oid)?;
        let commit_oid = self
            .repo
            .commit_tree(&tree_oid, None, "intent: workspace_claim")?;
        self.repo.update_ref(&ref_name, &commit_oid, None)?;
        Ok(commit_oid)
    }
}

// -----------------------------------------------------------------------------
// Ultra-compact tool specifications (interface-only, zero tutorial prose)
// -----------------------------------------------------------------------------

fn build_tool_spec(name: &str) -> Option<ToolSpec> {
    let spec = match name {
        "issue_list" => ToolSpec {
            name: "issue_list".into(),
            description: "List issues".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "state": { "type": "string", "enum": ["OPEN", "CLOSED", "ALL"] },
                    "label": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }),
        },
        "issue_get" => ToolSpec {
            name: "issue_get".into(),
            description: "Get issue".into(),
            input_schema: json!({
                "type": "object",
                "properties": { "number": { "type": "integer" } },
                "required": ["number"]
            }),
        },
        "issue_mutate" => ToolSpec {
            name: "issue_mutate".into(),
            description: "Create, update, comment, or close issue".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["create", "update", "comment", "close", "reopen"] },
                    "number": { "type": "integer" },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "author": { "type": "string" },
                    "labels": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["action"]
            }),
        },
        "workspace_claim" => ToolSpec {
            name: "workspace_claim".into(),
            description: "Claim scope intent on base commit".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "owner": { "type": "string" },
                    "task": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "mode": { "type": "string", "enum": ["read", "write", "extend", "delete", "rename"] }
                },
                "required": ["owner", "task", "paths"]
            }),
        },
        "pr_upsert" => ToolSpec {
            name: "pr_upsert".into(),
            description: "Create or update PR".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "number": { "type": "integer" },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "base": { "type": "string" },
                    "head": { "type": "string" },
                    "author": { "type": "string" },
                    "issue": { "type": "integer" }
                },
                "required": ["title", "head"]
            }),
        },
        "pr_inspect" => ToolSpec {
            name: "pr_inspect".into(),
            description: "Inspect PR and optional diff stat".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "number": { "type": "integer" },
                    "include_diff": { "type": "boolean" }
                },
                "required": ["number"]
            }),
        },
        "pr_review" => ToolSpec {
            name: "pr_review".into(),
            description: "Submit PR review verdict".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "number": { "type": "integer" },
                    "decision": { "type": "string", "enum": ["APPROVED", "CHANGES_REQUESTED", "COMMENTED"] },
                    "body": { "type": "string" },
                    "author": { "type": "string" },
                    "path": { "type": "string" },
                    "line": { "type": "integer" }
                },
                "required": ["number", "decision"]
            }),
        },
        "pr_integrate" => ToolSpec {
            name: "pr_integrate".into(),
            description: "Merge or close PR".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "number": { "type": "integer" },
                    "action": { "type": "string", "enum": ["merge", "close"] }
                },
                "required": ["number"]
            }),
        },
        _ => return None,
    };
    Some(spec)
}

fn tool_text_result(payload: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error
    })
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, AghError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| AghError::InvalidArgument(format!("missing string argument: {key}")))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn require_u64(args: &Value, key: &str) -> Result<u64, AghError> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| AghError::InvalidArgument(format!("missing integer argument: {key}")))
}

fn opt_string_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn require_string_vec(args: &Value, key: &str) -> Result<Vec<String>, AghError> {
    let arr = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| AghError::InvalidArgument(format!("missing array argument: {key}")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| AghError::InvalidArgument(format!("non-string entry in {key}")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn validate_git_ref_arg(value: &str, field: &str) -> Result<(), AghError> {
    if value.trim().is_empty() {
        return Err(AghError::InvalidArgument(format!(
            "{field} branch name must not be empty"
        )));
    }
    if value.starts_with('-') {
        return Err(AghError::InvalidArgument(format!(
            "{field} branch name must not start with '-': {value}"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(AghError::InvalidArgument(format!(
            "{field} branch name must not contain control characters"
        )));
    }
    Ok(())
}

fn normalize_scope_path(raw: &str) -> Result<String, AghError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(AghError::InvalidArgument(
            "path must not be empty or contain NUL bytes".to_string(),
        ));
    }
    let replaced = raw.replace('\\', "/");
    if replaced.starts_with('/') {
        return Err(AghError::InvalidArgument(format!(
            "path must be repository-relative (no leading '/'): {raw}"
        )));
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in replaced.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err(AghError::InvalidArgument(format!(
                        "path must not escape workspace root: {raw}"
                    )));
                }
            }
            seg => parts.push(seg),
        }
    }
    if parts.is_empty() {
        return Err(AghError::InvalidArgument(format!(
            "path resolves to empty path: {raw}"
        )));
    }
    Ok(parts.join("/"))
}
