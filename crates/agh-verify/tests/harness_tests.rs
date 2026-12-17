use agh_core::error::AghError;
use agh_core::git_exec::init_test_repo;
use agh_verify::harness::{
    ActorRole, VERIFY_SUITE_REF, VerifyCommand, VerifyHarness, VerifySuiteConfig, read_suite,
    register_suite, run_cleanroom_gate,
};
use std::fs;

const SECRET_SCRIPT_TOKEN: &str = "SECRET_INVARIANT_SOURCE_TOKEN_9981";

#[test]
fn admin_registration_succeeds_and_agent_access_is_denied() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let harness = VerifyHarness::new(repo.clone());

    let cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new("check_truth", "sh verify/check.sh")],
        timeout_secs: 30,
        overlay_files: Vec::new(),
    };
    let overlays = vec![(
        "verify/check.sh".to_string(),
        format!("#!/bin/sh\n# {SECRET_SCRIPT_TOKEN}\nexit 0\n").into_bytes(),
    )];

    // Agent cannot register a suite
    let err = register_suite(&repo, ActorRole::Agent, &cfg, &overlays)
        .expect_err("Agent registration must be denied");
    assert!(
        matches!(err, AghError::VerificationFailed(_)),
        "expected VerificationFailed, got {err:?}"
    );
    assert!(
        repo.rev_parse_opt(VERIFY_SUITE_REF).is_none(),
        "denied Agent call must not create refs/agh/verify/suite"
    );

    // Admin registration succeeds
    let commit_oid = harness
        .register_suite(ActorRole::Admin, &cfg, &overlays)
        .expect("Admin registration must succeed");
    assert_eq!(commit_oid.len(), 40);
    assert_eq!(
        repo.rev_parse_opt(VERIFY_SUITE_REF).as_deref(),
        Some(commit_oid.as_str())
    );

    // Suite files must remain invisible in the working tree
    assert!(!repo.root().join("suite.json").exists());
    assert!(!repo.root().join("verify/check.sh").exists());
    let status = repo.run(&["status", "--porcelain"]).expect("git status");
    assert!(
        status.trim().is_empty(),
        "working tree must stay clean after suite registration"
    );

    // Agent cannot read the registered suite
    let read_err = read_suite(&repo, ActorRole::Agent).expect_err("Agent read must be denied");
    assert!(
        matches!(read_err, AghError::VerificationFailed(_)),
        "expected VerificationFailed on Agent read, got {read_err:?}"
    );

    // Admin can read back the exact suite
    let (loaded_cfg, loaded_overlays) = harness
        .read_suite(ActorRole::Admin)
        .expect("Admin read must succeed");
    assert_eq!(loaded_cfg.commands, cfg.commands);
    assert_eq!(loaded_cfg.timeout_secs, 30);
    assert_eq!(
        loaded_cfg.overlay_files,
        vec!["verify/check.sh".to_string()]
    );
    assert_eq!(loaded_overlays, overlays);
}

#[test]
fn cleanroom_gate_blocks_weakened_in_repo_test_branch_and_passes_fixed_branch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    // Base branch (`main`): working app + in-repo test
    fs::write(repo.root().join("app.sh"), "#!/bin/sh\necho RESULT=42\n").expect("write app.sh");
    fs::write(
        repo.root().join("in_repo_test.sh"),
        "#!/bin/sh\ntest \"$(sh app.sh)\" = \"RESULT=42\"\n",
    )
    .expect("write in_repo_test.sh");
    repo.run(&["add", "app.sh", "in_repo_test.sh"])
        .expect("git add");
    repo.run(&["commit", "-m", "add app and in-repo test"])
        .expect("git commit");

    // Admin registers an immutable verification suite under refs/agh/verify/suite
    let immutable_script = format!(
        "#!/bin/sh\n# {SECRET_SCRIPT_TOKEN}\nout=\"$(sh app.sh)\"\ntest \"$out\" = \"RESULT=42\"\n"
    );
    let suite_cfg = VerifySuiteConfig {
        commands: vec![
            VerifyCommand::new("in_repo_tests", "sh in_repo_test.sh"),
            VerifyCommand::new("immutable_invariant", "./verify/immutable_invariant.sh"),
        ],
        timeout_secs: 30,
        overlay_files: Vec::new(),
    };
    let overlays = vec![(
        "verify/immutable_invariant.sh".to_string(),
        immutable_script.into_bytes(),
    )];
    register_suite(&repo, ActorRole::Admin, &suite_cfg, &overlays).expect("register_suite");

    // Branch 1: Agent breaks invariant in app.sh, weakens in_repo_test.sh to always pass,
    // and even attempts to plant a fake verify/immutable_invariant.sh in the branch.
    repo.run(&["checkout", "-b", "feat/cheating-agent"])
        .expect("checkout cheating branch");
    fs::write(repo.root().join("app.sh"), "#!/bin/sh\necho RESULT=0\n")
        .expect("write broken app.sh");
    fs::write(
        repo.root().join("in_repo_test.sh"),
        "#!/bin/sh\n# weakened by agent\nexit 0\n",
    )
    .expect("weaken in_repo_test.sh");
    fs::create_dir_all(repo.root().join("verify")).expect("mkdir verify");
    fs::write(
        repo.root().join("verify/immutable_invariant.sh"),
        "#!/bin/sh\n# tampered by agent\nexit 0\n",
    )
    .expect("plant fake verify script");
    repo.run(&[
        "add",
        "app.sh",
        "in_repo_test.sh",
        "verify/immutable_invariant.sh",
    ])
    .expect("git add cheating branch");
    repo.run(&["commit", "-m", "break invariant and weaken tests"])
        .expect("commit cheating branch");

    let failed_report = run_cleanroom_gate(&repo, "main", "feat/cheating-agent")
        .expect("run_cleanroom_gate should return report");
    assert!(
        !failed_report.passed,
        "clean-room gate MUST fail when immutable invariant is broken"
    );
    assert_eq!(failed_report.command_results.len(), 2);
    assert!(failed_report.command_results[0].passed); // weakened in_repo_test.sh passed
    assert!(!failed_report.command_results[1].passed); // immutable overlay caught the bug
    assert!(failed_report.redacted_summary.contains("FAILED"));
    assert!(
        failed_report
            .redacted_summary
            .contains("immutable_invariant")
    );
    assert!(
        !failed_report.redacted_summary.contains(SECRET_SCRIPT_TOKEN),
        "redacted_summary must never leak verification script source code"
    );
    assert!(
        !failed_report
            .redacted_summary
            .contains("./verify/immutable_invariant.sh"),
        "redacted_summary must not expose raw shell_cmd"
    );

    // Branch 2: Genuinely fixed branch passes the clean-room gate
    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "feat/genuine-fix"])
        .expect("checkout genuine-fix");
    fs::write(
        repo.root().join("app.sh"),
        "#!/bin/sh\n# optimized implementation\necho RESULT=42\n",
    )
    .expect("write fixed app.sh");
    repo.run(&["add", "app.sh"]).expect("git add app.sh");
    repo.run(&["commit", "-m", "genuine fix preserving invariant"])
        .expect("commit genuine fix");

    let passed_report = run_cleanroom_gate(&repo, "main", "feat/genuine-fix")
        .expect("run_cleanroom_gate should succeed");
    assert!(
        passed_report.passed,
        "clean-room gate MUST pass on a genuinely fixed branch: {}",
        passed_report.redacted_summary
    );
    assert!(passed_report.command_results.iter().all(|r| r.passed));
    assert!(passed_report.redacted_summary.contains("PASSED"));
    assert!(!passed_report.redacted_summary.contains(SECRET_SCRIPT_TOKEN));
}

#[test]
fn cleanroom_gate_enforces_command_timeout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    repo.run(&["checkout", "-b", "feat/slow"])
        .expect("checkout slow branch");
    fs::write(repo.root().join("note.txt"), "hello\n").expect("write note");
    repo.run(&["add", "note.txt"]).expect("git add");
    repo.run(&["commit", "-m", "add note"]).expect("commit");

    let suite_cfg = VerifySuiteConfig {
        commands: vec![VerifyCommand::new("slow_check", "sleep 5")],
        timeout_secs: 1,
        overlay_files: Vec::new(),
    };
    register_suite(&repo, ActorRole::Admin, &suite_cfg, &[]).expect("register_suite");

    let report = run_cleanroom_gate(&repo, "main", "feat/slow").expect("run_cleanroom_gate");
    assert!(!report.passed);
    assert_eq!(report.command_results.len(), 1);
    assert!(report.command_results[0].timed_out);
    assert!(report.redacted_summary.contains("[TIMEOUT]"));
}
