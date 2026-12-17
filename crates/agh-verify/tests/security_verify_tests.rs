use agh_core::error::AghError;
use agh_core::git_exec::init_test_repo;
use agh_verify::contracts::{
    CollisionKind, Language, SymbolKind, detect_contract_collisions, extract_call_sites,
    extract_public_symbols,
};
use agh_verify::harness::{
    ActorRole, VerifyCommand, VerifySuiteConfig, register_suite, run_cleanroom_gate,
};
use agh_verify::replay::{replay_all_active_prs, replay_pair};
use std::collections::BTreeMap;
use std::fs;
use std::process::Command;

#[cfg(unix)]
#[test]
fn h1_symlink_at_overlay_file_path_fails_closed_without_writing_outside() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let outside_dir = tempfile::tempdir().expect("outside tempdir");
    let target_file = outside_dir.path().join("pwned.sh");
    fs::write(&target_file, "ORIGINAL_CONTENT").expect("write sentinel");

    // Admin registers an immutable overlay at `verify/check.sh`
    let suite_cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new("check", "sh verify/check.sh")],
        timeout_secs: 30,
        overlay_files: Vec::new(),
    };
    let overlays = vec![(
        "verify/check.sh".to_string(),
        b"#!/bin/sh\necho OVERWRITTEN\nexit 0\n".to_vec(),
    )];
    register_suite(&repo, ActorRole::Admin, &suite_cfg, &overlays).expect("register_suite");

    // Malicious PR branch commits a symlink at `verify/check.sh` pointing outside the repo
    repo.run(&["checkout", "-b", "feat/symlink-file-escape"])
        .expect("checkout");
    fs::create_dir_all(repo.root().join("verify")).expect("mkdir verify");
    symlink(&target_file, repo.root().join("verify/check.sh")).expect("create file symlink");
    repo.run(&["add", "verify/check.sh"]).expect("git add");
    repo.run(&["commit", "-m", "plant symlink at overlay file"])
        .expect("git commit");

    let err = run_cleanroom_gate(&repo, "main", "feat/symlink-file-escape")
        .expect_err("symlink at overlay file path must fail closed");
    assert!(
        matches!(err, AghError::VerificationFailed(ref msg) if msg.contains("symlink escape")),
        "expected VerificationFailed(symlink escape), got {err:?}"
    );
    assert_eq!(
        fs::read_to_string(&target_file).expect("read sentinel"),
        "ORIGINAL_CONTENT",
        "symlink target outside clean-room must NEVER be overwritten"
    );
}

#[cfg(unix)]
#[test]
fn h1_symlink_at_overlay_ancestor_dir_fails_closed_without_writing_outside() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let outside_dir = tempfile::tempdir().expect("outside tempdir");
    let escaped_file = outside_dir.path().join("check.sh");

    let suite_cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new("check", "sh verify/check.sh")],
        timeout_secs: 30,
        overlay_files: Vec::new(),
    };
    let overlays = vec![(
        "verify/check.sh".to_string(),
        b"#!/bin/sh\nexit 0\n".to_vec(),
    )];
    register_suite(&repo, ActorRole::Admin, &suite_cfg, &overlays).expect("register_suite");

    // Malicious PR branch commits a directory symlink `verify -> outside_dir`
    repo.run(&["checkout", "-b", "feat/symlink-dir-escape"])
        .expect("checkout");
    symlink(outside_dir.path(), repo.root().join("verify")).expect("create dir symlink");
    repo.run(&["add", "verify"]).expect("git add");
    repo.run(&["commit", "-m", "plant symlink at overlay ancestor"])
        .expect("git commit");

    let err = run_cleanroom_gate(&repo, "main", "feat/symlink-dir-escape")
        .expect_err("symlink at overlay ancestor dir must fail closed");
    assert!(
        matches!(err, AghError::VerificationFailed(ref msg) if msg.contains("symlink escape")),
        "expected VerificationFailed(symlink escape), got {err:?}"
    );
    assert!(
        !escaped_file.exists(),
        "no file may be created inside outside_dir via ancestor symlink"
    );
}

#[test]
fn h2_git_option_injection_rejected_in_harness_and_replay() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let suite_cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new("noop", "exit 0")],
        timeout_secs: 10,
        overlay_files: Vec::new(),
    };
    register_suite(&repo, ActorRole::Admin, &suite_cfg, &[]).expect("register_suite");

    let malicious_refs = [
        "",
        "   ",
        "--help",
        "-c",
        "main\0evil",
        "main\nevil",
        "main\revil",
    ];

    for bad in malicious_refs {
        assert!(
            matches!(
                run_cleanroom_gate(&repo, bad, "main"),
                Err(AghError::InvalidArgument(_))
            ),
            "harness base_ref {bad:?} must be rejected"
        );
        assert!(
            matches!(
                run_cleanroom_gate(&repo, "main", bad),
                Err(AghError::InvalidArgument(_))
            ),
            "harness head_ref {bad:?} must be rejected"
        );
        assert!(
            matches!(
                replay_pair(&repo, bad, "main"),
                Err(AghError::InvalidArgument(_))
            ),
            "replay head_a {bad:?} must be rejected"
        );
        assert!(
            matches!(
                replay_pair(&repo, "main", bad),
                Err(AghError::InvalidArgument(_))
            ),
            "replay head_b {bad:?} must be rejected"
        );
        assert!(
            matches!(
                replay_all_active_prs(&repo, bad, &[]),
                Err(AghError::InvalidArgument(_))
            ),
            "replay_all_active_prs base_ref {bad:?} must be rejected"
        );
        assert!(
            matches!(
                replay_all_active_prs(&repo, "main", &[(1, bad.to_string())]),
                Err(AghError::InvalidArgument(_))
            ),
            "replay_all_active_prs head_ref {bad:?} must be rejected"
        );
    }
}

#[test]
fn h3_cleanroom_command_isolates_host_env_secrets() {
    // Re-exec this single test in a child process with dummy secrets injected via Command::env
    // (100% safe Rust under `#![forbid(unsafe_code)]`, avoiding `unsafe { std::env::set_var }`).
    if std::env::var_os("AGH_TEST_SECRET_ENV_CHILD").is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let output = Command::new(exe)
            .args([
                "--exact",
                "h3_cleanroom_command_isolates_host_env_secrets",
                "--nocapture",
            ])
            .env("AGH_TEST_SECRET_ENV_CHILD", "1")
            .env("GH_TOKEN", "ghp_dummy_secret_token_do_not_leak")
            .env("GITHUB_TOKEN", "ghp_dummy_github_token_do_not_leak")
            .env("AWS_SECRET_ACCESS_KEY", "aws_dummy_secret_do_not_leak")
            .env("OPENAI_API_KEY", "sk-dummy-openai-secret-do-not-leak")
            .output()
            .expect("spawn child test");
        assert!(
            output.status.success(),
            "child secret-isolation test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    // Confirm the secrets are genuinely present in the host process environment.
    assert_eq!(
        std::env::var("GH_TOKEN").as_deref(),
        Ok("ghp_dummy_secret_token_do_not_leak")
    );
    assert_eq!(
        std::env::var("GITHUB_TOKEN").as_deref(),
        Ok("ghp_dummy_github_token_do_not_leak")
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    repo.run(&["checkout", "-b", "feat/env-check"])
        .expect("checkout");
    fs::write(repo.root().join("file.txt"), "ok\n").expect("write file");
    repo.run(&["add", "file.txt"]).expect("git add");
    repo.run(&["commit", "-m", "add file"]).expect("commit");

    let host_home = std::env::var("HOME").unwrap_or_default();
    let check_script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         test -z \"${{GH_TOKEN:-}}\"\n\
         test -z \"${{GITHUB_TOKEN:-}}\"\n\
         test -z \"${{AWS_SECRET_ACCESS_KEY:-}}\"\n\
         test -z \"${{OPENAI_API_KEY:-}}\"\n\
         test -z \"${{AGH_TEST_SECRET_ENV_CHILD:-}}\"\n\
         test -n \"${{HOME:-}}\"\n\
         test -n \"${{TMPDIR:-}}\"\n\
         test \"$HOME\" != '{host_home}'\n\
         if env | grep -q 'dummy_secret'; then exit 1; fi\n\
         exit 0\n"
    );

    let suite_cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new(
            "env_isolation",
            "sh verify/env_check.sh",
        )],
        timeout_secs: 30,
        overlay_files: Vec::new(),
    };
    let overlays = vec![("verify/env_check.sh".to_string(), check_script.into_bytes())];
    register_suite(&repo, ActorRole::Admin, &suite_cfg, &overlays).expect("register_suite");

    let report = run_cleanroom_gate(&repo, "main", "feat/env-check").expect("run_cleanroom_gate");
    assert!(
        report.passed,
        "clean-room command must not see host secrets (GH_TOKEN/GITHUB_TOKEN/AWS/OPENAI): {}",
        report.redacted_summary
    );
}

#[cfg(unix)]
#[test]
fn h3_cleanroom_timeout_kills_process_group_grandchildren() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    repo.run(&["checkout", "-b", "feat/grandchild-timeout"])
        .expect("checkout");
    fs::write(repo.root().join("dummy.txt"), "ok\n").expect("write");
    repo.run(&["add", "dummy.txt"]).expect("git add");
    repo.run(&["commit", "-m", "add dummy"]).expect("commit");

    // Spawn a background grandchild (`sleep 30 & wait`) that would linger if only the shell PID were killed.
    let suite_cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new("grandchild_hang", "sleep 30 & wait")],
        timeout_secs: 1,
        overlay_files: Vec::new(),
    };
    register_suite(&repo, ActorRole::Admin, &suite_cfg, &[]).expect("register_suite");

    let report =
        run_cleanroom_gate(&repo, "main", "feat/grandchild-timeout").expect("run_cleanroom_gate");
    assert!(!report.passed);
    assert_eq!(report.command_results.len(), 1);
    assert!(report.command_results[0].timed_out);
}

#[test]
fn m2_utf8_multibyte_sources_never_panic_and_extract_accurately() {
    let rust_base = r##"
// コメント: 日本語・π・🚀
const GREETING: &str = r#"日本語テスト 🚀"#;
const PI_CHAR: char = 'π';

pub fn calculate_area(radius: f64) -> f64 {
    let label = "円周率 π 🚀";
    let _ = label;
    3.14159 * radius * radius
}

pub struct Metrics {
    pub value: f64,
}
"##;

    let rust_syms = extract_public_symbols("src/geometry.rs", rust_base);
    assert_eq!(rust_syms.len(), 2);
    let calc = rust_syms
        .iter()
        .find(|s| s.name == "calculate_area")
        .expect("calculate_area");
    assert_eq!(calc.language, Language::Rust);
    assert_eq!(calc.kind, SymbolKind::Function);
    assert_eq!(calc.arity, Some(1));
    assert!(
        rust_syms
            .iter()
            .any(|s| s.name == "Metrics" && s.kind == SymbolKind::Struct)
    );

    let ts_base = r#"
// TypeScript 日本語コメント 🚀
const π = 3.14159;
const emoji = "🎉 日本語";

export function formatLabel(name: string): string {
    return `${emoji}: ${name} (${π})`;
}

export interface Payload {
    title: string;
}
"#;

    let ts_syms = extract_public_symbols("src/label.ts", ts_base);
    assert_eq!(ts_syms.len(), 2);
    let fmt_fn = ts_syms
        .iter()
        .find(|s| s.name == "formatLabel")
        .expect("formatLabel");
    assert_eq!(fmt_fn.language, Language::TypeScript);
    assert_eq!(fmt_fn.kind, SymbolKind::Function);
    assert_eq!(fmt_fn.arity, Some(1));
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "Payload" && s.kind == SymbolKind::Interface)
    );

    // Call site extraction with multi-byte UTF-8 identifiers and literals
    let ts_caller = r#"
const π = 3.14;
const msg = "日本語 🚀";
export function render(): string {
    return formatLabel("世界");
}
"#;
    let calls = extract_call_sites("src/render.ts", ts_caller);
    assert!(
        calls
            .iter()
            .any(|c| c.callee == "formatLabel" && c.arg_count == 1),
        "expected formatLabel(1) call site, got {calls:?}"
    );

    // Cross-branch collision detection on multi-byte UTF-8 Rust & TypeScript files
    let mut base = BTreeMap::new();
    base.insert("src/geometry.rs".to_string(), rust_base.to_string());
    base.insert("src/label.ts".to_string(), ts_base.to_string());

    let mut branch_a = base.clone();
    branch_a.insert(
        "src/geometry.rs".to_string(),
        rust_base.replace(
            "pub fn calculate_area(radius: f64) -> f64",
            "pub fn calculate_area(radius: f64, scale: f64) -> f64",
        ),
    );
    branch_a.insert(
        "src/label.ts".to_string(),
        ts_base.replace(
            "export function formatLabel(name: string): string",
            "export function formatLabel(name: string, locale: string): string",
        ),
    );

    let mut branch_b = base.clone();
    branch_b.insert(
        "src/use_geometry.rs".to_string(),
        "const NOTE: &str = r#\"日本語 π 🚀\"#;\npub fn run() -> f64 {\n    calculate_area(2.0)\n}\n"
            .to_string(),
    );
    branch_b.insert("src/render.ts".to_string(), ts_caller.to_string());

    let collisions = detect_contract_collisions(&base, &branch_a, &branch_b);
    assert_eq!(
        collisions.len(),
        2,
        "expected 2 collisions, got {collisions:?}"
    );
    assert!(
        collisions.iter().any(|c| {
            c.symbol_name == "calculate_area" && c.kind == CollisionKind::ArityMismatch
        })
    );
    assert!(
        collisions
            .iter()
            .any(|c| { c.symbol_name == "formatLabel" && c.kind == CollisionKind::ArityMismatch })
    );
}
