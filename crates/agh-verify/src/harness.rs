//! Clean-room immutable verification harness (`refs/agh/verify/*`).
//!
//! Prevents agents from passing verification solely by weakening in-repo tests:
//! - Only [`ActorRole::Admin`] can register or inspect the immutable suite stored at
//!   `refs/agh/verify/suite` (completely invisible to normal working trees).
//! - [`run_cleanroom_gate`] computes the candidate merged tree via `git merge-tree --write-tree`,
//!   materializes it into a fresh `tempfile::TempDir` via `git archive`, overlays the immutable
//!   verification files, runs every configured command, and returns a redacted [`GateReport`]
//!   that reports pass/fail status without leaking verification script source code.

use agh_core::error::{AghError, Result};
use agh_core::git_exec::GitRepo;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Git ref storing the immutable Admin-managed verification suite.
pub const VERIFY_SUITE_REF: &str = "refs/agh/verify/suite";

const SUITE_CONFIG_BLOB: &str = "suite.json";
const OVERLAY_TREE_PREFIX: &str = "overlay/";

/// A relative path and raw file contents bundled as an immutable clean-room overlay.
pub type OverlayFile = (String, Vec<u8>);

/// Registered verification suite configuration paired with its immutable overlay files.
pub type SuiteBundle = (VerifySuiteConfig, Vec<OverlayFile>);

fn default_timeout_secs() -> u64 {
    120
}

/// Caller privilege role for verification harness operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorRole {
    Admin,
    Agent,
}

/// A single named shell command executed inside the clean-room verification directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyCommand {
    pub name: String,
    pub shell_cmd: String,
}

impl VerifyCommand {
    pub fn new(name: impl Into<String>, shell_cmd: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            shell_cmd: shell_cmd.into(),
        }
    }
}

/// Configuration for an immutable clean-room verification suite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifySuiteConfig {
    /// Ordered list of named shell commands to execute in the clean room.
    pub commands: Vec<VerifyCommand>,
    /// Per-command execution timeout in seconds (`0` disables timeout).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Relative paths of overlay files bundled under `refs/agh/verify/suite`.
    #[serde(default)]
    pub overlay_files: Vec<String>,
}

impl Default for VerifySuiteConfig {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            timeout_secs: default_timeout_secs(),
            overlay_files: Vec::new(),
        }
    }
}

/// Redacted execution outcome of a single verification command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub name: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
}

/// Deterministic clean-room merge gate report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateReport {
    pub passed: bool,
    pub merged_tree_oid: String,
    pub suite_commit_oid: String,
    pub command_results: Vec<CommandResult>,
    /// Redacted human/LLM-readable summary reporting only pass/fail status without exposing
    /// verification script source code or shell commands.
    pub redacted_summary: String,
}

/// Handle for managing and executing the immutable clean-room verification suite.
#[derive(Debug, Clone)]
pub struct VerifyHarness {
    repo: GitRepo,
}

impl VerifyHarness {
    pub fn new(repo: GitRepo) -> Self {
        Self { repo }
    }

    pub fn repo(&self) -> &GitRepo {
        &self.repo
    }

    /// Registers or updates the immutable verification suite under `refs/agh/verify/suite`.
    pub fn register_suite(
        &self,
        role: ActorRole,
        config: &VerifySuiteConfig,
        overlay_files: &[(String, Vec<u8>)],
    ) -> Result<String> {
        register_suite(&self.repo, role, config, overlay_files)
    }

    /// Reads the registered verification suite (Admin-only).
    pub fn read_suite(&self, role: ActorRole) -> Result<SuiteBundle> {
        read_suite(&self.repo, role)
    }

    /// Runs the clean-room merge gate against `base_ref` and `head_ref`.
    pub fn run_cleanroom_gate(&self, base_ref: &str, head_ref: &str) -> Result<GateReport> {
        run_cleanroom_gate(&self.repo, base_ref, head_ref)
    }
}

/// Registers an immutable verification suite under `refs/agh/verify/suite`.
///
/// Enforces [`ActorRole::Admin`]; calling with [`ActorRole::Agent`] returns
/// [`AghError::VerificationFailed`].
pub fn register_suite(
    repo: &GitRepo,
    role: ActorRole,
    config: &VerifySuiteConfig,
    overlay_files: &[(String, Vec<u8>)],
) -> Result<String> {
    if role != ActorRole::Admin {
        return Err(AghError::VerificationFailed(
            "access denied: only Admin may register refs/agh/verify/suite".to_string(),
        ));
    }

    if config.commands.is_empty() {
        return Err(AghError::InvalidArgument(
            "verification suite must contain at least one command".to_string(),
        ));
    }

    for cmd in &config.commands {
        if cmd.name.trim().is_empty() || cmd.shell_cmd.trim().is_empty() {
            return Err(AghError::InvalidArgument(
                "verification command name and shell_cmd must be non-empty".to_string(),
            ));
        }
    }

    let mut normalized_overlays: Vec<(String, &[u8])> = Vec::with_capacity(overlay_files.len());
    let mut seen_paths = BTreeSet::new();
    for (raw_path, bytes) in overlay_files {
        let rel = validate_overlay_path(raw_path)?;
        if !seen_paths.insert(rel.clone()) {
            return Err(AghError::InvalidArgument(format!(
                "duplicate overlay file path: {rel}"
            )));
        }
        normalized_overlays.push((rel, bytes.as_slice()));
    }
    normalized_overlays.sort_by(|a, b| a.0.cmp(&b.0));

    let stored_config = VerifySuiteConfig {
        commands: config.commands.clone(),
        timeout_secs: config.timeout_secs,
        overlay_files: normalized_overlays.iter().map(|(p, _)| p.clone()).collect(),
    };
    let config_bytes = serde_json::to_vec_pretty(&stored_config)?;
    let config_blob_oid = repo.write_blob(&config_bytes)?;

    // Build an isolated Git tree using a temporary GIT_INDEX_FILE so the real working tree
    // and repository index are never touched.
    let tmp_index_dir = tempfile::tempdir()?;
    let tmp_index_path = tmp_index_dir.path().join("verify-suite.index");

    run_git_with_index(
        repo,
        &tmp_index_path,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{config_blob_oid},{SUITE_CONFIG_BLOB}"),
        ],
    )?;

    for (rel_path, bytes) in &normalized_overlays {
        let blob_oid = repo.write_blob(bytes)?;
        let mode = if bytes.starts_with(b"#!") {
            "100755"
        } else {
            "100644"
        };
        let tree_path = format!("{OVERLAY_TREE_PREFIX}{rel_path}");
        run_git_with_index(
            repo,
            &tmp_index_path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("{mode},{blob_oid},{tree_path}"),
            ],
        )?;
    }

    let tree_oid = run_git_with_index(repo, &tmp_index_path, &["write-tree"])?
        .trim()
        .to_string();

    let parent_oid = repo.rev_parse_opt(VERIFY_SUITE_REF);
    let commit_oid = repo.commit_tree(
        &tree_oid,
        parent_oid.as_deref(),
        "agh: register immutable verification suite\n\nAgh-Event: verify-suite-register\n",
    )?;
    repo.update_ref(VERIFY_SUITE_REF, &commit_oid, parent_oid.as_deref())?;

    Ok(commit_oid)
}

/// Reads the registered verification suite from `refs/agh/verify/suite`.
///
/// Enforces [`ActorRole::Admin`]; calling with [`ActorRole::Agent`] returns
/// [`AghError::VerificationFailed`] to prevent agents from inspecting hidden verification tests.
pub fn read_suite(repo: &GitRepo, role: ActorRole) -> Result<SuiteBundle> {
    if role != ActorRole::Admin {
        return Err(AghError::VerificationFailed(
            "access denied: Agent role cannot read refs/agh/verify/suite".to_string(),
        ));
    }
    let (_, bundle) = load_suite_internal(repo)?;
    Ok(bundle)
}

/// Executes the clean-room merge gate for merging `head_ref` into `base_ref`.
///
/// 1. Computes the candidate merged tree using `git merge-tree --write-tree`.
/// 2. Materializes that tree into a fresh `tempfile::TempDir` via `git archive`.
/// 3. Overlays the immutable files from `refs/agh/verify/suite`.
/// 4. Runs all configured verification commands and returns a redacted [`GateReport`].
pub fn run_cleanroom_gate(repo: &GitRepo, base_ref: &str, head_ref: &str) -> Result<GateReport> {
    validate_git_ref_arg(base_ref, "base_ref")?;
    validate_git_ref_arg(head_ref, "head_ref")?;
    let (suite_commit_oid, (config, overlays)) = load_suite_internal(repo)?;
    let merged_tree_oid = compute_merged_tree(repo, base_ref, head_ref)?;

    let cleanroom = tempfile::tempdir()?;
    materialize_tree_via_archive(repo, &merged_tree_oid, cleanroom.path())?;
    apply_immutable_overlays(cleanroom.path(), &overlays)?;

    let mut command_results = Vec::with_capacity(config.commands.len());
    for cmd in &config.commands {
        let result = run_cleanroom_command(cleanroom.path(), cmd, config.timeout_secs)?;
        command_results.push(result);
    }

    let passed = command_results.iter().all(|r| r.passed);
    let redacted_summary = format_redacted_summary(passed, &command_results);

    Ok(GateReport {
        passed,
        merged_tree_oid,
        suite_commit_oid,
        command_results,
        redacted_summary,
    })
}

fn load_suite_internal(repo: &GitRepo) -> Result<(String, SuiteBundle)> {
    let suite_commit_oid =
        repo.rev_parse_opt(VERIFY_SUITE_REF)
            .ok_or_else(|| AghError::NotFound {
                kind: "verify_suite".to_string(),
                id: VERIFY_SUITE_REF.to_string(),
            })?;

    let config_bytes = repo.cat_file(&format!("{suite_commit_oid}:{SUITE_CONFIG_BLOB}"))?;
    let config: VerifySuiteConfig = serde_json::from_slice(&config_bytes)?;

    let mut overlays = Vec::with_capacity(config.overlay_files.len());
    for rel_path in &config.overlay_files {
        let validated = validate_overlay_path(rel_path)?;
        let spec = format!("{suite_commit_oid}:{OVERLAY_TREE_PREFIX}{validated}");
        let content = repo.cat_file(&spec)?;
        overlays.push((validated, content));
    }

    Ok((suite_commit_oid, (config, overlays)))
}

fn validate_overlay_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(AghError::InvalidArgument(format!(
            "invalid overlay path: {raw:?}"
        )));
    }

    let mut normalized_parts = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    AghError::InvalidArgument(format!("non-UTF-8 overlay path: {raw:?}"))
                })?;
                normalized_parts.push(s);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AghError::InvalidArgument(format!(
                    "overlay path must be relative without '..': {raw:?}"
                )));
            }
        }
    }

    if normalized_parts.is_empty() {
        return Err(AghError::InvalidArgument(format!(
            "overlay path resolves to empty path: {raw:?}"
        )));
    }

    Ok(normalized_parts.join("/"))
}

fn run_git_with_index(repo: &GitRepo, index_path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repo.root())
        .env("GIT_INDEX_FILE", index_path)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(AghError::GitCommand {
            cmd: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn validate_git_ref_arg(arg: &str, label: &str) -> Result<()> {
    if arg.trim().is_empty() || arg.starts_with('-') || arg.chars().any(char::is_control) {
        return Err(AghError::InvalidArgument(format!(
            "invalid git {label}: {arg:?}"
        )));
    }
    Ok(())
}

fn compute_merged_tree(repo: &GitRepo, base_ref: &str, head_ref: &str) -> Result<String> {
    validate_git_ref_arg(base_ref, "base_ref")?;
    validate_git_ref_arg(head_ref, "head_ref")?;
    let output = Command::new("git")
        .current_dir(repo.root())
        .args(["merge-tree", "--write-tree", base_ref, head_ref])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("merge conflict between {base_ref} and {head_ref}")
        } else {
            stderr
        };
        return Err(AghError::VerificationFailed(format!(
            "clean-room merge-tree failed: {detail}"
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let tree_oid = stdout
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AghError::VerificationFailed(
                "git merge-tree --write-tree returned empty tree OID".to_string(),
            )
        })?;

    Ok(tree_oid.to_string())
}

fn materialize_tree_via_archive(repo: &GitRepo, tree_oid: &str, dest: &Path) -> Result<()> {
    validate_git_ref_arg(tree_oid, "tree_oid")?;
    let archive_output = Command::new("git")
        .current_dir(repo.root())
        .args(["archive", "--format=tar", tree_oid])
        .output()?;

    if !archive_output.status.success() {
        return Err(AghError::GitCommand {
            cmd: format!("git archive --format=tar {tree_oid}"),
            stderr: String::from_utf8_lossy(&archive_output.stderr)
                .trim()
                .to_string(),
        });
    }

    let mut tar_child = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(dest)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = tar_child.stdin.take() {
        stdin.write_all(&archive_output.stdout)?;
    }

    let tar_output = tar_child.wait_with_output()?;
    if !tar_output.status.success() {
        return Err(AghError::VerificationFailed(format!(
            "failed to extract clean-room archive: {}",
            String::from_utf8_lossy(&tar_output.stderr).trim()
        )));
    }

    Ok(())
}

fn apply_immutable_overlays(dest: &Path, overlays: &[(String, Vec<u8>)]) -> Result<()> {
    let canonical_dest = fs::canonicalize(dest)?;
    for (rel_path, bytes) in overlays {
        let validated = validate_overlay_path(rel_path)?;

        // Fail closed if any ancestor component or the target file itself is a symlink
        // (prevents a malicious PR from planting a symlink to escape the clean-room).
        let mut current = dest.to_path_buf();
        for comp in Path::new(&validated).components() {
            current.push(comp);
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(AghError::VerificationFailed(
                            "symlink escape detected in clean-room overlay path".to_string(),
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }

        let full_path = dest.join(&validated);
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)?;
            let canonical_parent = fs::canonicalize(parent)?;
            if !canonical_parent.starts_with(&canonical_dest) {
                return Err(AghError::VerificationFailed(
                    "symlink escape detected in clean-room overlay path".to_string(),
                ));
            }
        }
        fs::write(&full_path, bytes)?;
        set_executable_if_shebang(&full_path, bytes)?;
    }
    Ok(())
}

#[cfg(unix)]
fn set_executable_if_shebang(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if bytes.starts_with(b"#!") {
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_executable_if_shebang(_path: &Path, _bytes: &[u8]) -> Result<()> {
    Ok(())
}

const SAFE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "RUSTUP_HOME",
    "CARGO_HOME",
];

fn run_cleanroom_command(
    cleanroom_dir: &Path,
    cmd: &VerifyCommand,
    timeout_secs: u64,
) -> Result<CommandResult> {
    let start = Instant::now();
    let sandbox_env_dir = tempfile::tempdir()?;
    let sandbox_home = sandbox_env_dir.path().join("home");
    let sandbox_tmp = sandbox_env_dir.path().join("tmp");
    fs::create_dir_all(&sandbox_home)?;
    fs::create_dir_all(&sandbox_tmp)?;

    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(&cmd.shell_cmd)
        .current_dir(cleanroom_dir)
        .env_clear()
        .env("HOME", &sandbox_home)
        .env("TMPDIR", &sandbox_tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    for key in SAFE_ENV_ALLOWLIST {
        if let Some(val) = std::env::var_os(key) {
            command.env(key, val);
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = command.spawn()?;

    let timeout = if timeout_secs > 0 {
        Some(Duration::from_secs(timeout_secs))
    } else {
        None
    };

    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(CommandResult {
                name: cmd.name.clone(),
                passed: status.success(),
                exit_code: status.code(),
                timed_out: false,
                duration_ms: start.elapsed().as_millis(),
            });
        }

        if let Some(limit) = timeout
            && start.elapsed() >= limit
        {
            #[cfg(unix)]
            {
                let _ = Command::new("kill")
                    .args(["-9", &format!("-{}", child.id())])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok(CommandResult {
                name: cmd.name.clone(),
                passed: false,
                exit_code: None,
                timed_out: true,
                duration_ms: start.elapsed().as_millis(),
            });
        }

        std::thread::sleep(Duration::from_millis(10));
    }
}

fn format_redacted_summary(passed: bool, results: &[CommandResult]) -> String {
    let passed_count = results.iter().filter(|r| r.passed).count();
    let total = results.len();
    let status = if passed { "PASSED" } else { "FAILED" };

    let mut summary = String::new();
    let _ = writeln!(
        summary,
        "Clean-room verification gate: {status} ({passed_count}/{total} checks passed)"
    );
    for r in results {
        if r.timed_out {
            let _ = writeln!(summary, "- [TIMEOUT] {} ({}ms)", r.name, r.duration_ms);
        } else if r.passed {
            let code = r.exit_code.unwrap_or(0);
            let _ = writeln!(
                summary,
                "- [PASS] {} (exit={}, {}ms)",
                r.name, code, r.duration_ms
            );
        } else {
            let code = r
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            let _ = writeln!(
                summary,
                "- [FAIL] {} (exit={}, {}ms)",
                r.name, code, r.duration_ms
            );
        }
    }
    summary
}
