//! Local event hook engine with `max_rounds` circuit breaker (Phase 2-3, #12).
//!
//! Reads event subscriptions from `.git/agh/hooks.toml`, executes `sync` hooks
//! (capturing exit status, stdout, and stderr) or spawns `async` hooks without
//! blocking, and tracks per-event/entity round counts in
//! `.git/agh/hook_rounds.json` to prevent infinite agent review loops.

use crate::error::Result;
use crate::git_exec::GitRepo;
use crate::lock::FileLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default circuit-breaker limit before escalating to a human.
pub const DEFAULT_MAX_ROUNDS: u32 = 3;

const HOOKS_CONFIG_FILE: &str = "hooks.toml";
const HOOK_ROUNDS_FILE: &str = "hook_rounds.json";
const HOOK_ROUNDS_LOCK_FILE: &str = "hook_rounds.lock";

const BLOCKED_HOOK_ENV_KEYS: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "BASH_ENV",
    "ENV",
];

fn is_blocked_hook_env_key(key: &str) -> bool {
    BLOCKED_HOOK_ENV_KEYS
        .iter()
        .any(|blocked| key.eq_ignore_ascii_case(blocked))
}

fn default_max_rounds() -> u32 {
    DEFAULT_MAX_ROUNDS
}

/// Lifecycle events that local hooks can subscribe to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    OnIssueCreated,
    OnPrOpened,
    OnPrUpdated,
    OnReviewSubmitted,
}

impl HookEvent {
    /// Canonical snake_case event identifier used in `hooks.toml`, env vars, and round keys.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OnIssueCreated => "on_issue_created",
            Self::OnPrOpened => "on_pr_opened",
            Self::OnPrUpdated => "on_pr_updated",
            Self::OnReviewSubmitted => "on_review_submitted",
        }
    }
}

impl fmt::Display for HookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution mode for a configured hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    /// Execute and wait for completion, capturing exit status, stdout, and stderr.
    #[default]
    Sync,
    /// Spawn in the background without blocking the caller.
    Async,
}

/// Specification of a single hook entry in `.git/agh/hooks.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSpec {
    /// Optional human-readable label for this hook.
    #[serde(default)]
    pub name: Option<String>,
    /// Event that triggers this hook (required in `[[hooks]]`; optional under event-specific tables).
    #[serde(default)]
    pub event: Option<HookEvent>,
    /// Command executable or shell command line.
    pub command: String,
    /// Optional explicit argument list passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Synchronous (blocking) or asynchronous (background) execution mode.
    #[serde(default)]
    pub mode: HookMode,
    /// Optional per-hook override for `max_rounds`.
    #[serde(default)]
    pub max_rounds: Option<u32>,
    /// Optional static environment variables injected into the hook process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional timeout in seconds for synchronous hook execution.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Deserializable configuration loaded from `.git/agh/hooks.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    /// Maximum rounds allowed per `(event, entity_id)` before circuit-breaking.
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u32,
    /// Generic hook entries (filtered by `HookSpec::event`).
    #[serde(default)]
    pub hooks: Vec<HookSpec>,
    /// Hooks subscribed to `on_issue_created`.
    #[serde(default)]
    pub on_issue_created: Vec<HookSpec>,
    /// Hooks subscribed to `on_pr_opened`.
    #[serde(default)]
    pub on_pr_opened: Vec<HookSpec>,
    /// Hooks subscribed to `on_pr_updated`.
    #[serde(default)]
    pub on_pr_updated: Vec<HookSpec>,
    /// Hooks subscribed to `on_review_submitted`.
    #[serde(default)]
    pub on_review_submitted: Vec<HookSpec>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            max_rounds: DEFAULT_MAX_ROUNDS,
            hooks: Vec::new(),
            on_issue_created: Vec::new(),
            on_pr_opened: Vec::new(),
            on_pr_updated: Vec::new(),
            on_review_submitted: Vec::new(),
        }
    }
}

impl HooksConfig {
    /// Parse a `HooksConfig` from a TOML string.
    pub fn parse_toml(src: &str) -> Result<Self> {
        Ok(toml::from_str(src)?)
    }

    /// Return all hook specifications subscribed to `event` in declaration order.
    pub fn hooks_for(&self, event: HookEvent) -> Vec<&HookSpec> {
        let dedicated = match event {
            HookEvent::OnIssueCreated => &self.on_issue_created,
            HookEvent::OnPrOpened => &self.on_pr_opened,
            HookEvent::OnPrUpdated => &self.on_pr_updated,
            HookEvent::OnReviewSubmitted => &self.on_review_submitted,
        };
        let mut matched: Vec<&HookSpec> = dedicated.iter().collect();
        matched.extend(self.hooks.iter().filter(|spec| spec.event == Some(event)));
        matched
    }
}

/// Output captured from a synchronous hook execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncExecutionResult {
    pub hook_name: Option<String>,
    pub command: String,
    pub exit_code: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Metadata returned when an asynchronous hook is spawned in the background.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsyncSpawnResult {
    pub hook_name: Option<String>,
    pub command: String,
    pub pid: u32,
}

/// Per-hook execution result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookRunResult {
    Sync(SyncExecutionResult),
    Async(AsyncSpawnResult),
}

/// Outcome of dispatching an event through [`HookEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookOutcome {
    /// No hooks were configured for the dispatched event.
    NoHooks,
    /// Hooks were executed/spawned within the configured `max_rounds` budget.
    Executed {
        entity_id: String,
        round: u32,
        max_rounds: u32,
        results: Vec<HookRunResult>,
    },
    /// Circuit breaker tripped (`round > max_rounds`); no hooks were spawned.
    EscalatedToHuman {
        entity_id: String,
        rounds: u32,
        max_rounds: u32,
    },
}

/// Persistent round-counter state stored in `.git/agh/hook_rounds.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RoundState {
    #[serde(default)]
    rounds: BTreeMap<String, u32>,
}

/// Local event hook dispatcher backed by `.git/agh/hooks.toml` and `.git/agh/hook_rounds.json`.
#[derive(Debug, Clone)]
pub struct HookEngine {
    repo_root: PathBuf,
    agh_dir: PathBuf,
    config: HooksConfig,
}

impl HookEngine {
    /// Load hook configuration from `.git/agh/hooks.toml` inside `repo`.
    ///
    /// If `.git/agh/hooks.toml` does not exist yet, returns an engine with
    /// [`HooksConfig::default()`].
    pub fn load_from_repo(repo: &GitRepo) -> Result<Self> {
        let agh_dir = repo.agh_dir();
        let config_path = agh_dir.join(HOOKS_CONFIG_FILE);
        let config = if config_path.exists() {
            let raw = fs::read_to_string(&config_path)?;
            HooksConfig::parse_toml(&raw)?
        } else {
            HooksConfig::default()
        };

        Ok(Self {
            repo_root: repo.root().to_path_buf(),
            agh_dir,
            config,
        })
    }

    /// Return the loaded hook configuration.
    pub fn config(&self) -> &HooksConfig {
        &self.config
    }

    /// Path to `.git/agh/hooks.toml` for `repo`.
    pub fn hooks_config_path(repo: &GitRepo) -> PathBuf {
        repo.agh_dir().join(HOOKS_CONFIG_FILE)
    }

    /// Path to `.git/agh/hook_rounds.json`.
    pub fn rounds_file_path(&self) -> PathBuf {
        self.agh_dir.join(HOOK_ROUNDS_FILE)
    }

    /// Canonical round-tracking key for an `(event, entity_id)` pair.
    pub fn round_key(event: HookEvent, entity_id: &str) -> String {
        format!("{}:{entity_id}", event.as_str())
    }

    /// Read the currently persisted round count for `(event, entity_id)`.
    pub fn round_count(&self, event: HookEvent, entity_id: &str) -> Result<u32> {
        let state = self.read_rounds_unlocked()?;
        Ok(state
            .rounds
            .get(&Self::round_key(event, entity_id))
            .copied()
            .unwrap_or(0))
    }

    /// Reset the persisted round counter for `(event, entity_id)` (e.g. after human intervention).
    pub fn reset_rounds(&self, event: HookEvent, entity_id: &str) -> Result<()> {
        fs::create_dir_all(&self.agh_dir)?;
        let _guard = FileLock::lock_exclusive(self.agh_dir.join(HOOK_ROUNDS_LOCK_FILE))?;

        let mut state = self.read_rounds_unlocked()?;
        state.rounds.remove(&Self::round_key(event, entity_id));
        self.write_rounds_unlocked(&state)
    }

    /// Dispatch `event` for `entity_id`, injecting `env_vars` into each matched hook process.
    ///
    /// Tracks rounds in `.git/agh/hook_rounds.json` and enforces the `max_rounds`
    /// circuit breaker: when the next round exceeds `max_rounds`, no hook process
    /// is spawned and [`HookOutcome::EscalatedToHuman`] is returned.
    pub fn dispatch<K, V, I>(
        &self,
        event: HookEvent,
        entity_id: &str,
        env_vars: I,
    ) -> Result<HookOutcome>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let matched = self.config.hooks_for(event);
        if matched.is_empty() {
            return Ok(HookOutcome::NoHooks);
        }

        let effective_max_rounds = matched
            .iter()
            .filter_map(|spec| spec.max_rounds)
            .min()
            .unwrap_or(self.config.max_rounds);

        let key = Self::round_key(event, entity_id);
        let next_round = self.try_advance_round(&key, effective_max_rounds)?;
        if next_round > effective_max_rounds {
            return Ok(HookOutcome::EscalatedToHuman {
                entity_id: entity_id.to_string(),
                rounds: next_round,
                max_rounds: effective_max_rounds,
            });
        }

        let caller_env: Vec<(String, String)> = env_vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect();

        let mut results = Vec::with_capacity(matched.len());
        for spec in matched {
            let run_result = self.execute_hook(
                spec,
                event,
                entity_id,
                next_round,
                effective_max_rounds,
                &caller_env,
            )?;
            results.push(run_result);
        }

        Ok(HookOutcome::Executed {
            entity_id: entity_id.to_string(),
            round: next_round,
            max_rounds: effective_max_rounds,
            results,
        })
    }

    fn try_advance_round(&self, key: &str, max_rounds: u32) -> Result<u32> {
        fs::create_dir_all(&self.agh_dir)?;
        let _guard = FileLock::lock_exclusive(self.agh_dir.join(HOOK_ROUNDS_LOCK_FILE))?;

        let mut state = self.read_rounds_unlocked()?;
        let current = state.rounds.get(key).copied().unwrap_or(0);
        let next = current.saturating_add(1);
        if next > max_rounds {
            return Ok(next);
        }

        state.rounds.insert(key.to_string(), next);
        self.write_rounds_unlocked(&state)?;
        Ok(next)
    }

    fn read_rounds_unlocked(&self) -> Result<RoundState> {
        let path = self.rounds_file_path();
        if !path.exists() {
            return Ok(RoundState::default());
        }
        let raw = fs::read_to_string(&path)?;
        if raw.trim().is_empty() {
            return Ok(RoundState::default());
        }
        Ok(serde_json::from_str(&raw)?)
    }

    fn write_rounds_unlocked(&self, state: &RoundState) -> Result<()> {
        let path = self.rounds_file_path();
        let serialized = serde_json::to_string_pretty(state)?;
        let tmp_path = self.agh_dir.join(format!("{HOOK_ROUNDS_FILE}.tmp"));
        fs::write(&tmp_path, serialized)?;
        fs::rename(&tmp_path, &path)?;
        Ok(())
    }

    fn execute_hook(
        &self,
        spec: &HookSpec,
        event: HookEvent,
        entity_id: &str,
        round: u32,
        max_rounds: u32,
        caller_env: &[(String, String)],
    ) -> Result<HookRunResult> {
        let mut cmd = build_command(spec, &self.repo_root);

        for (k, v) in &spec.env {
            if !is_blocked_hook_env_key(k) {
                cmd.env(k, v);
            }
        }
        for (k, v) in caller_env {
            cmd.env(k, v);
        }

        // Apply trusted AGH_* env vars last so hook configs and callers cannot spoof them.
        cmd.env("AGH_HOOK_EVENT", event.as_str())
            .env("AGH_ENTITY_ID", entity_id)
            .env("AGH_HOOK_ROUND", round.to_string())
            .env("AGH_HOOK_MAX_ROUNDS", max_rounds.to_string())
            .env("AGH_REPO_ROOT", &self.repo_root);

        match spec.mode {
            HookMode::Sync => {
                if let Some(timeout_secs) = spec.timeout_secs {
                    execute_sync_with_timeout(cmd, spec, timeout_secs)
                } else {
                    let output = cmd.output()?;
                    Ok(HookRunResult::Sync(SyncExecutionResult {
                        hook_name: spec.name.clone(),
                        command: spec.command.clone(),
                        exit_code: output.status.code(),
                        success: output.status.success(),
                        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
                    }))
                }
            }
            HookMode::Async => {
                let mut child = cmd
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?;
                let pid = child.id();
                // Reap the background child process so zombie entries do not accumulate.
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                Ok(HookRunResult::Async(AsyncSpawnResult {
                    hook_name: spec.name.clone(),
                    command: spec.command.clone(),
                    pid,
                }))
            }
        }
    }
}

fn execute_sync_with_timeout(
    mut cmd: Command,
    spec: &HookSpec,
    timeout_secs: u64,
) -> Result<HookRunResult> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout_handle = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut timed_out = false;
    let status = loop {
        if let Some(exit_status) = child.try_wait()? {
            break exit_status;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let mut stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
    if timed_out {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!("hook timed out after {timeout_secs}s"));
    }

    Ok(HookRunResult::Sync(SyncExecutionResult {
        hook_name: spec.name.clone(),
        command: spec.command.clone(),
        exit_code: if timed_out { None } else { status.code() },
        success: !timed_out && status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
        stderr,
    }))
}

fn build_command(spec: &HookSpec, repo_root: &Path) -> Command {
    let mut cmd = if spec.args.is_empty() && spec.command.chars().any(char::is_whitespace) {
        #[cfg(windows)]
        {
            let mut c = Command::new("cmd");
            c.args(["/C", &spec.command]);
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("sh");
            c.args(["-c", &spec.command]);
            c
        }
    } else {
        let mut c = Command::new(&spec.command);
        c.args(&spec.args);
        c
    };
    cmd.current_dir(repo_root);
    cmd
}
