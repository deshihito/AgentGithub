#![allow(dead_code)]
//! `agh init` & `gh`-compatible Issue CLI — implemented in Phase 1-4 (#8).

use agh_core::error::{AghError, Result};
use agh_core::git_exec::GitRepo;
use agh_core::hooks::{HookEngine, HookEvent, HookOutcome, HookRunResult};
use agh_core::types::{Comment, Issue, IssueState, now_unix_secs};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Map, Value};
use std::fs;

const ISSUES_REF_PREFIX: &str = "refs/agh/issues/";
const INIT_META_REF: &str = "refs/agh/meta/init";
const CONFIG_FILE_NAME: &str = "config.toml";

/// Arguments for `agh init`.
#[derive(Debug, Clone, Default, Args)]
pub struct InitArgs {
    /// Override the default branch recorded in `.git/agh/config.toml`.
    #[arg(long)]
    pub default_branch: Option<String>,

    /// Overwrite existing `.git/agh/config.toml` if already initialized.
    #[arg(long, default_value_t = false)]
    pub force: bool,
}

/// Top-level wrapper for `agh issue <subcommand>`.
#[derive(Debug, Clone, Args)]
pub struct IssueArgs {
    #[command(subcommand)]
    pub command: IssueCommand,
}

/// `gh issue`-compatible subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum IssueCommand {
    /// Create a new local issue.
    Create(IssueCreateArgs),
    /// List local issues.
    List(IssueListArgs),
    /// View a local issue.
    View(IssueViewArgs),
    /// Add a comment to a local issue.
    Comment(IssueCommentArgs),
    /// Edit a local issue.
    Edit(IssueEditArgs),
    /// Close a local issue.
    Close(IssueCloseArgs),
    /// Reopen a closed local issue.
    Reopen(IssueReopenArgs),
}

/// State filter for `agh issue list --state`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum IssueStateFilter {
    #[default]
    Open,
    Closed,
    All,
}

/// Arguments for `agh issue create`.
#[derive(Debug, Clone, Args)]
pub struct IssueCreateArgs {
    /// Supply a title.
    #[arg(short, long)]
    pub title: String,

    /// Supply a body.
    #[arg(short, long, default_value = "")]
    pub body: String,

    /// Add labels by name (repeatable or comma-separated).
    #[arg(short, long = "label", value_delimiter = ',')]
    pub labels: Vec<String>,

    /// Assign people by their login (repeatable or comma-separated).
    #[arg(short, long = "assignee", value_delimiter = ',')]
    pub assignees: Vec<String>,
}

/// Arguments for `agh issue list`.
#[derive(Debug, Clone, Args)]
pub struct IssueListArgs {
    /// Filter by state: open, closed, or all.
    #[arg(short, long, value_enum, default_value_t = IssueStateFilter::Open)]
    pub state: IssueStateFilter,

    /// Filter by label (repeatable or comma-separated).
    #[arg(short, long = "label", value_delimiter = ',')]
    pub labels: Vec<String>,

    /// Output JSON with the specified comma-separated fields.
    #[arg(long)]
    pub json: Option<String>,
}

/// Arguments for `agh issue view`.
#[derive(Debug, Clone, Args)]
pub struct IssueViewArgs {
    /// Issue number.
    pub number: u64,

    /// View issue comments.
    #[arg(short, long, default_value_t = false)]
    pub comments: bool,

    /// Output JSON with the specified comma-separated fields.
    #[arg(long)]
    pub json: Option<String>,
}

/// Arguments for `agh issue comment`.
#[derive(Debug, Clone, Args)]
pub struct IssueCommentArgs {
    /// Issue number.
    pub number: u64,

    /// The comment body text.
    #[arg(short, long)]
    pub body: String,
}

/// Arguments for `agh issue edit`.
#[derive(Debug, Clone, Args)]
pub struct IssueEditArgs {
    /// Issue number.
    pub number: u64,

    /// Set the new title.
    #[arg(short, long)]
    pub title: Option<String>,

    /// Set the new body.
    #[arg(short, long)]
    pub body: Option<String>,

    /// Add labels by name (repeatable or comma-separated).
    #[arg(long = "add-label", value_delimiter = ',')]
    pub add_labels: Vec<String>,
}

/// Arguments for `agh issue close`.
#[derive(Debug, Clone, Args)]
pub struct IssueCloseArgs {
    /// Issue number.
    pub number: u64,

    /// Reason for closing (e.g. completed, "not planned").
    #[arg(short, long)]
    pub reason: Option<String>,
}

/// Arguments for `agh issue reopen`.
#[derive(Debug, Clone, Args)]
pub struct IssueReopenArgs {
    /// Issue number.
    pub number: u64,
}

/// Initialize `.git/agh/config.toml` and internal metadata ref without polluting the working tree.
pub fn run_init(repo: &GitRepo) -> Result<String> {
    run_init_with_args(repo, &InitArgs::default())
}

/// Initialize `.git/agh/config.toml` and internal metadata ref with explicit `InitArgs`.
pub fn run_init_with_args(repo: &GitRepo, args: &InitArgs) -> Result<String> {
    let agh_dir = repo.agh_dir();
    fs::create_dir_all(&agh_dir)?;

    let default_branch = match &args.default_branch {
        Some(b) => {
            if b.chars()
                .any(|c| c == '\n' || c == '\r' || c == '\0' || c.is_control())
            {
                return Err(AghError::InvalidArgument(
                    "default_branch must not contain control characters".to_string(),
                ));
            }
            let trimmed = b.trim();
            if trimmed.is_empty() {
                detect_default_branch(repo)
            } else {
                trimmed.to_string()
            }
        }
        None => detect_default_branch(repo),
    };
    if default_branch
        .chars()
        .any(|c| c == '\n' || c == '\r' || c == '\0' || c.is_control())
    {
        return Err(AghError::InvalidArgument(
            "default_branch must not contain control characters".to_string(),
        ));
    }

    let config_path = agh_dir.join(CONFIG_FILE_NAME);
    let wrote_config = if !config_path.exists() || args.force {
        let config_toml = format!(
            "version = 1\ndefault_branch = \"{}\"\nref_prefix = \"refs/agh\"\n",
            escape_toml_string(&default_branch)
        );
        fs::write(&config_path, config_toml)?;
        true
    } else {
        false
    };

    if repo.rev_parse_opt(INIT_META_REF).is_none() {
        let meta = serde_json::json!({
            "version": 1,
            "default_branch": default_branch,
            "initialized_at": now_unix_secs(),
        });
        let blob_oid = repo.write_blob(&serde_json::to_vec_pretty(&meta)?)?;
        let tree_oid = repo.write_single_file_tree("meta.json", &blob_oid)?;
        let msg = format!(
            "Initialize AgentGithub metadata\n\nAgh-Entity: meta\nAgh-Event: repo.initialized\nAgh-Default-Branch: {default_branch}\n"
        );
        let commit_oid = repo.commit_tree(&tree_oid, None, &msg)?;
        repo.update_ref(INIT_META_REF, &commit_oid, None)?;
    }

    if wrote_config {
        Ok(format!(
            "Initialized AgentGithub in {} (default branch: {default_branch})",
            config_path.display()
        ))
    } else {
        Ok(format!(
            "AgentGithub already initialized at {}",
            config_path.display()
        ))
    }
}

/// Dispatch an `IssueCommand` against the given `GitRepo` and return formatted CLI output.
pub fn run_issue(repo: &GitRepo, cmd: &IssueCommand) -> Result<String> {
    match cmd {
        IssueCommand::Create(args) => run_issue_create(repo, args),
        IssueCommand::List(args) => run_issue_list(repo, args),
        IssueCommand::View(args) => run_issue_view(repo, args),
        IssueCommand::Comment(args) => run_issue_comment(repo, args),
        IssueCommand::Edit(args) => run_issue_edit(repo, args),
        IssueCommand::Close(args) => run_issue_close(repo, args),
        IssueCommand::Reopen(args) => run_issue_reopen(repo, args),
    }
}

/// Create a new issue under `refs/agh/issues/<n>`.
pub fn create_issue(repo: &GitRepo, args: &IssueCreateArgs) -> Result<Issue> {
    let title = args.title.trim();
    if title.is_empty() {
        return Err(AghError::InvalidArgument(
            "issue title cannot be empty".to_string(),
        ));
    }

    let number = next_issue_number(repo)?;
    let now = now_unix_secs();
    let author = detect_author(repo);
    let labels = normalize_unique(&args.labels);
    let assignees = normalize_unique(&args.assignees);

    let issue = Issue {
        number,
        title: title.to_string(),
        body: args.body.clone(),
        state: IssueState::Open,
        author,
        labels,
        assignees,
        comments: Vec::new(),
        upstream_number: None,
        created_at: now,
        updated_at: now,
    };

    write_issue(repo, &issue, "issue.created", None)?;
    dispatch_auto_hooks(
        repo,
        HookEvent::OnIssueCreated,
        &format!("issue-{}", issue.number),
        [
            ("AGH_ISSUE_NUMBER", issue.number.to_string()),
            ("AGH_ISSUE_TITLE", issue.title.clone()),
        ],
    )?;
    Ok(issue)
}

/// Read a single issue from `refs/agh/issues/<number>`.
pub fn read_issue(repo: &GitRepo, number: u64) -> Result<Issue> {
    let ref_name = issue_ref(number);
    if repo.rev_parse_opt(&ref_name).is_none() {
        return Err(AghError::NotFound {
            kind: "issue".to_string(),
            id: number.to_string(),
        });
    }
    let bytes = repo.cat_file(&format!("{ref_name}:state.json"))?;
    let issue: Issue = serde_json::from_slice(&bytes)?;
    Ok(issue)
}

/// List all issues stored under `refs/agh/issues/`, sorted ascending by issue number.
pub fn list_all_issues(repo: &GitRepo) -> Result<Vec<Issue>> {
    let refs = repo.list_refs(ISSUES_REF_PREFIX)?;
    let mut numbers: Vec<u64> = refs
        .iter()
        .filter_map(|(name, _)| {
            name.strip_prefix(ISSUES_REF_PREFIX)
                .and_then(|s| s.parse::<u64>().ok())
        })
        .collect();
    numbers.sort_unstable();

    let mut issues = Vec::with_capacity(numbers.len());
    for number in numbers {
        issues.push(read_issue(repo, number)?);
    }
    Ok(issues)
}

/// Project an `Issue` into a `gh`-compatible JSON object containing only `fields`.
pub fn project_issue_json(issue: &Issue, fields: &[String]) -> Result<Value> {
    let mut map = Map::new();
    for field in fields {
        match field.as_str() {
            "number" => {
                map.insert("number".to_string(), serde_json::json!(issue.number));
            }
            "title" => {
                map.insert("title".to_string(), serde_json::json!(issue.title));
            }
            "state" => {
                map.insert("state".to_string(), serde_json::json!(issue.state));
            }
            "body" => {
                map.insert("body".to_string(), serde_json::json!(issue.body));
            }
            "labels" => {
                map.insert("labels".to_string(), serde_json::json!(issue.labels));
            }
            "assignees" => {
                map.insert("assignees".to_string(), serde_json::json!(issue.assignees));
            }
            "comments" => {
                map.insert("comments".to_string(), serde_json::json!(issue.comments));
            }
            other => {
                return Err(AghError::InvalidArgument(format!(
                    "unknown --json field '{other}'; supported fields: number, title, state, body, labels, assignees, comments"
                )));
            }
        }
    }
    Ok(Value::Object(map))
}

fn run_issue_create(repo: &GitRepo, args: &IssueCreateArgs) -> Result<String> {
    let issue = create_issue(repo, args)?;
    Ok(format!("Created issue #{}: {}", issue.number, issue.title))
}

fn run_issue_list(repo: &GitRepo, args: &IssueListArgs) -> Result<String> {
    let all = list_all_issues(repo)?;
    let filter_labels = normalize_unique(&args.labels);

    let filtered: Vec<Issue> = all
        .into_iter()
        .filter(|issue| match args.state {
            IssueStateFilter::Open => issue.state == IssueState::Open,
            IssueStateFilter::Closed => issue.state == IssueState::Closed,
            IssueStateFilter::All => true,
        })
        .filter(|issue| {
            filter_labels.iter().all(|req| {
                issue
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case(req))
            })
        })
        .collect();

    if let Some(raw_fields) = &args.json {
        let fields = parse_json_fields(raw_fields)?;
        let projected: Vec<Value> = filtered
            .iter()
            .map(|issue| project_issue_json(issue, &fields))
            .collect::<Result<Vec<_>>>()?;
        return Ok(serde_json::to_string_pretty(&Value::Array(projected))?);
    }

    if filtered.is_empty() {
        return Ok("No issues match your search".to_string());
    }

    let lines: Vec<String> = filtered
        .iter()
        .map(|issue| {
            let state = state_label(issue.state);
            let labels = issue.labels.join(", ");
            format!("#{}\t{}\t{}\t{}", issue.number, state, issue.title, labels)
        })
        .collect();
    Ok(lines.join("\n"))
}

fn run_issue_view(repo: &GitRepo, args: &IssueViewArgs) -> Result<String> {
    let issue = read_issue(repo, args.number)?;

    if let Some(raw_fields) = &args.json {
        let fields = parse_json_fields(raw_fields)?;
        let projected = project_issue_json(&issue, &fields)?;
        return Ok(serde_json::to_string_pretty(&projected)?);
    }

    let mut out = String::new();
    out.push_str(&format!("title:\t{}\n", issue.title));
    out.push_str(&format!("state:\t{}\n", state_label(issue.state)));
    out.push_str(&format!("author:\t{}\n", issue.author));
    out.push_str(&format!("labels:\t{}\n", issue.labels.join(", ")));
    out.push_str(&format!("assignees:\t{}\n", issue.assignees.join(", ")));
    out.push_str(&format!("number:\t{}\n", issue.number));
    out.push_str("--\n");
    out.push_str(&issue.body);

    if args.comments {
        out.push_str("\n--\ncomments:\n");
        if issue.comments.is_empty() {
            out.push_str("(no comments)");
        } else {
            for comment in &issue.comments {
                out.push_str(&format!(
                    "#{} @{}: {}\n",
                    comment.id, comment.author, comment.body
                ));
            }
        }
    }

    Ok(out)
}

fn run_issue_comment(repo: &GitRepo, args: &IssueCommentArgs) -> Result<String> {
    let body = args.body.trim();
    if body.is_empty() {
        return Err(AghError::InvalidArgument(
            "comment body cannot be empty".to_string(),
        ));
    }

    let mut issue = read_issue(repo, args.number)?;
    let next_id = issue
        .comments
        .iter()
        .map(|c| c.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| AghError::Storage("comment sequence overflow".to_string()))?;
    let now = now_unix_secs();

    issue.comments.push(Comment {
        id: next_id,
        author: detect_author(repo),
        body: body.to_string(),
        created_at: now,
        path: None,
        line: None,
        resolved: false,
    });
    issue.updated_at = now;

    write_issue(repo, &issue, "issue.commented", None)?;
    Ok(format!(
        "Added comment #{} to issue #{}",
        next_id, issue.number
    ))
}

fn run_issue_edit(repo: &GitRepo, args: &IssueEditArgs) -> Result<String> {
    let mut issue = read_issue(repo, args.number)?;

    if let Some(title) = &args.title {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(AghError::InvalidArgument(
                "issue title cannot be empty".to_string(),
            ));
        }
        issue.title = trimmed.to_string();
    }

    if let Some(body) = &args.body {
        issue.body = body.clone();
    }

    for label in normalize_unique(&args.add_labels) {
        if !issue
            .labels
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&label))
        {
            issue.labels.push(label);
        }
    }

    issue.updated_at = now_unix_secs();
    write_issue(repo, &issue, "issue.edited", None)?;
    Ok(format!("Updated issue #{}: {}", issue.number, issue.title))
}

fn run_issue_close(repo: &GitRepo, args: &IssueCloseArgs) -> Result<String> {
    let mut issue = read_issue(repo, args.number)?;
    issue.state = IssueState::Closed;
    issue.updated_at = now_unix_secs();

    let reason = args
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());

    write_issue(repo, &issue, "issue.closed", reason)?;

    match reason {
        Some(r) => Ok(format!("Closed issue #{} (reason: {r})", issue.number)),
        None => Ok(format!("Closed issue #{}", issue.number)),
    }
}

fn run_issue_reopen(repo: &GitRepo, args: &IssueReopenArgs) -> Result<String> {
    let mut issue = read_issue(repo, args.number)?;
    issue.state = IssueState::Open;
    issue.updated_at = now_unix_secs();

    write_issue(repo, &issue, "issue.reopened", None)?;
    Ok(format!("Reopened issue #{}", issue.number))
}

fn write_issue(
    repo: &GitRepo,
    issue: &Issue,
    event_kind: &str,
    close_reason: Option<&str>,
) -> Result<String> {
    let ref_name = issue_ref(issue.number);
    let parent_oid = repo.rev_parse_opt(&ref_name);

    let json_bytes = serde_json::to_vec_pretty(issue)?;
    let blob_oid = repo.write_blob(&json_bytes)?;
    let tree_oid = repo.write_single_file_tree("state.json", &blob_oid)?;

    let mut message = format!(
        "{event_kind}: #{} {}\n\nAgh-Entity: issue\nAgh-Issue-Number: {}\nAgh-Event: {event_kind}\nAgh-State: {}\n",
        issue.number,
        issue.title,
        issue.number,
        state_label(issue.state)
    );
    if let Some(reason) = close_reason {
        message.push_str(&format!("Agh-Close-Reason: {reason}\n"));
    }

    let commit_oid = repo.commit_tree(&tree_oid, parent_oid.as_deref(), &message)?;
    repo.update_ref(&ref_name, &commit_oid, parent_oid.as_deref())?;
    Ok(commit_oid)
}

fn issue_ref(number: u64) -> String {
    format!("{ISSUES_REF_PREFIX}{number}")
}

fn next_issue_number(repo: &GitRepo) -> Result<u64> {
    let refs = repo.list_refs(ISSUES_REF_PREFIX)?;
    let max_num = refs
        .iter()
        .filter_map(|(name, _)| {
            name.strip_prefix(ISSUES_REF_PREFIX)
                .and_then(|s| s.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(0);
    max_num
        .checked_add(1)
        .ok_or_else(|| AghError::Storage("issue sequence overflow".to_string()))
}

fn parse_json_fields(raw: &str) -> Result<Vec<String>> {
    let fields: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if fields.is_empty() {
        return Err(AghError::InvalidArgument(
            "--json requires at least one field name".to_string(),
        ));
    }
    Ok(fields)
}

fn normalize_unique(items: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn state_label(state: IssueState) -> &'static str {
    match state {
        IssueState::Open => "OPEN",
        IssueState::Closed => "CLOSED",
    }
}

fn detect_default_branch(repo: &GitRepo) -> String {
    repo.run(&["symbolic-ref", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "main".to_string())
}

fn detect_author(repo: &GitRepo) -> String {
    repo.run(&["config", "user.name"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local-agent".to_string())
}

fn escape_toml_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn dispatch_auto_hooks<K, V, I>(
    repo: &GitRepo,
    event: HookEvent,
    entity_id: &str,
    env_vars: I,
) -> Result<()>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let outcome = HookEngine::load_from_repo(repo)?.dispatch(event, entity_id, env_vars)?;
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
