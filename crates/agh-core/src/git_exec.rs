use crate::error::{AghError, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Validate a Git ref, OID, or revision argument to prevent option injection
/// and control-character smuggling.
pub fn validate_git_ref_arg(arg: &str) -> Result<()> {
    if arg.is_empty() {
        return Err(AghError::InvalidArgument(
            "git ref argument cannot be empty".to_string(),
        ));
    }
    if arg.starts_with('-') {
        return Err(AghError::InvalidArgument(format!(
            "git ref argument cannot start with '-': '{arg}'"
        )));
    }
    if arg.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(AghError::InvalidArgument(
            "git ref argument cannot contain control characters".to_string(),
        ));
    }
    Ok(())
}

/// Thin, deterministic wrapper around Git plumbing commands (`git hash-object`,
/// `git commit-tree`, `git update-ref`, `git merge-tree`, `git worktree`, etc.).
#[derive(Debug, Clone)]
pub struct GitRepo {
    root: PathBuf,
    git_dir: PathBuf,
}

impl GitRepo {
    /// Discover a Git repository starting from `path`.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self> {
        let start = path.as_ref();
        let top = run_git_raw(start, &["rev-parse", "--show-toplevel"])
            .map_err(|_| AghError::NotAGitRepo(start.display().to_string()))?;
        let common = run_git_raw(start, &["rev-parse", "--git-common-dir"])
            .map_err(|_| AghError::NotAGitRepo(start.display().to_string()))?;
        let root = PathBuf::from(top.trim());
        let raw_git_dir = PathBuf::from(common.trim());
        let git_dir = if raw_git_dir.is_absolute() {
            raw_git_dir
        } else {
            start.join(raw_git_dir)
        };
        Ok(Self { root, git_dir })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    pub fn agh_dir(&self) -> PathBuf {
        self.git_dir.join("agh")
    }

    /// Execute an arbitrary git subcommand in the repository root.
    pub fn run(&self, args: &[&str]) -> Result<String> {
        run_git_raw(&self.root, args)
    }

    /// Execute a git subcommand with bytes written to stdin.
    pub fn run_with_stdin(&self, args: &[&str], input: &[u8]) -> Result<String> {
        let mut child = Command::new("git")
            .current_dir(&self.root)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input)?;
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(AghError::GitCommand {
                cmd: format!("git {}", args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Resolve a ref or revision to its full 40-char OID, returning `None` if absent.
    pub fn rev_parse_opt(&self, rev: &str) -> Option<String> {
        if validate_git_ref_arg(rev).is_err() {
            return None;
        }
        self.run(&["rev-parse", "--verify", "--quiet", rev])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Write raw bytes as a Git blob object and return its OID.
    pub fn write_blob(&self, data: &[u8]) -> Result<String> {
        let out = self.run_with_stdin(&["hash-object", "-w", "--stdin"], data)?;
        Ok(out.trim().to_string())
    }

    /// Read raw bytes from a Git object by OID or `<rev>:<path>`.
    pub fn cat_file(&self, spec: &str) -> Result<Vec<u8>> {
        validate_git_ref_arg(spec)?;
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(["cat-file", "-p", spec])
            .output()?;
        if !output.status.success() {
            return Err(AghError::GitCommand {
                cmd: format!("git cat-file -p {spec}"),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(output.stdout)
    }

    /// Create a tree object containing a single file (`name` -> `blob_oid`) and return its OID.
    pub fn write_single_file_tree(&self, name: &str, blob_oid: &str) -> Result<String> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains(['\0', '\n', '\r', '\t', '/', '\\'])
        {
            return Err(AghError::InvalidArgument(format!(
                "invalid tree entry name: '{name}'"
            )));
        }
        validate_git_ref_arg(blob_oid)?;
        let entry = format!("100644 blob {blob_oid}\t{name}\n");
        let out = self.run_with_stdin(&["mktree"], entry.as_bytes())?;
        Ok(out.trim().to_string())
    }

    /// Create a commit object with optional parent OID and return the new commit OID.
    pub fn commit_tree(
        &self,
        tree_oid: &str,
        parent_oid: Option<&str>,
        message: &str,
    ) -> Result<String> {
        validate_git_ref_arg(tree_oid)?;
        if let Some(parent) = parent_oid {
            validate_git_ref_arg(parent)?;
        }
        let mut args = vec!["commit-tree", tree_oid];
        if let Some(parent) = parent_oid {
            args.push("-p");
            args.push(parent);
        }
        let mut child = Command::new("git")
            .current_dir(&self.root)
            .env("GIT_AUTHOR_NAME", "AgentGithub")
            .env("GIT_AUTHOR_EMAIL", "agh@local.invalid")
            .env("GIT_COMMITTER_NAME", "AgentGithub")
            .env("GIT_COMMITTER_EMAIL", "agh@local.invalid")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(message.as_bytes())?;
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(AghError::GitCommand {
                cmd: format!("git {}", args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Atomically update a Git ref (optionally guarded by `old_oid` for CAS).
    pub fn update_ref(&self, ref_name: &str, new_oid: &str, old_oid: Option<&str>) -> Result<()> {
        validate_git_ref_arg(ref_name)?;
        validate_git_ref_arg(new_oid)?;
        if let Some(old) = old_oid
            && !old.is_empty()
        {
            validate_git_ref_arg(old)?;
        }
        let mut args = vec!["update-ref", "--", ref_name, new_oid];
        if let Some(old) = old_oid {
            args.push(old);
        }
        self.run(&args)?;
        Ok(())
    }

    /// List all refs matching a prefix (e.g. `refs/agh/issues/`), returning `(ref_name, oid)`.
    pub fn list_refs(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        validate_git_ref_arg(prefix)?;
        let out = self.run(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "--",
            prefix,
        ])?;
        let mut pairs = Vec::new();
        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((name, oid)) = trimmed.split_once(' ') {
                pairs.push((name.to_string(), oid.to_string()));
            }
        }
        Ok(pairs)
    }
}

fn run_git_raw(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git").current_dir(cwd).args(args).output()?;
    if !output.status.success() {
        return Err(AghError::GitCommand {
            cmd: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Helper for integration tests: initializes a fresh temporary Git repo with an initial commit on `main`.
pub fn init_test_repo(dir: &Path) -> Result<GitRepo> {
    run_git_raw(dir, &["init", "-b", "main"])?;
    run_git_raw(dir, &["config", "user.name", "Test User"])?;
    run_git_raw(dir, &["config", "user.email", "test@local.invalid"])?;
    std::fs::write(dir.join("README.md"), "# Test Repo\n")?;
    run_git_raw(dir, &["add", "README.md"])?;
    run_git_raw(dir, &["commit", "-m", "initial commit"])?;
    GitRepo::discover(dir)
}
