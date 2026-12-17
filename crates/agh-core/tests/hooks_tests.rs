use agh_core::git_exec::init_test_repo;
use agh_core::hooks::{
    DEFAULT_MAX_ROUNDS, HookEngine, HookEvent, HookMode, HookOutcome, HookRunResult, HooksConfig,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

fn write_executable_script(path: &std::path::Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod +x");
}

#[test]
fn parse_hooks_toml_supports_generic_and_event_tables() {
    let raw = r#"
max_rounds = 4

[[hooks]]
name = "issue-triage"
event = "on_issue_created"
command = "echo"
args = ["triage"]
mode = "sync"

[[on_pr_opened]]
name = "local-reviewer"
command = "./scripts/review.sh"
mode = "sync"
[on_pr_opened.env]
REVIEW_LEVEL = "strict"

[[on_pr_updated]]
name = "bg-test"
command = "cargo test"
mode = "async"

[[on_review_submitted]]
name = "notify"
command = "echo"
args = ["reviewed"]
max_rounds = 2
"#;

    let cfg = HooksConfig::parse_toml(raw).expect("parse hooks.toml");
    assert_eq!(cfg.max_rounds, 4);
    assert_eq!(cfg.hooks_for(HookEvent::OnIssueCreated).len(), 1);
    assert_eq!(cfg.hooks_for(HookEvent::OnPrOpened).len(), 1);
    assert_eq!(cfg.hooks_for(HookEvent::OnPrUpdated).len(), 1);
    assert_eq!(cfg.hooks_for(HookEvent::OnReviewSubmitted).len(), 1);

    let pr_hook = cfg.hooks_for(HookEvent::OnPrOpened)[0];
    assert_eq!(pr_hook.name.as_deref(), Some("local-reviewer"));
    assert_eq!(pr_hook.mode, HookMode::Sync);
    assert_eq!(
        pr_hook.env.get("REVIEW_LEVEL").map(String::as_str),
        Some("strict")
    );

    let upd_hook = cfg.hooks_for(HookEvent::OnPrUpdated)[0];
    assert_eq!(upd_hook.mode, HookMode::Async);

    let rev_hook = cfg.hooks_for(HookEvent::OnReviewSubmitted)[0];
    assert_eq!(rev_hook.max_rounds, Some(2));
}

#[test]
fn load_from_repo_defaults_when_hooks_toml_missing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let engine = HookEngine::load_from_repo(&repo).expect("load_from_repo");
    assert_eq!(engine.config().max_rounds, DEFAULT_MAX_ROUNDS);
    let outcome = engine
        .dispatch(HookEvent::OnPrOpened, "pr-1", BTreeMap::<&str, &str>::new())
        .expect("dispatch");
    assert_eq!(outcome, HookOutcome::NoHooks);
}

#[test]
fn sync_hook_on_pr_opened_passes_env_vars_and_trips_circuit_breaker_at_round_4() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let log_file = tmp.path().join("hook_invocations.log");
    let script_path = tmp.path().join("review_hook.sh");
    write_executable_script(
        &script_path,
        &format!(
            r#"#!/bin/sh
echo "event=$AGH_HOOK_EVENT entity=$AGH_ENTITY_ID round=$AGH_HOOK_ROUND max=$AGH_HOOK_MAX_ROUNDS pr_branch=$AGH_PR_BRANCH static=$STATIC_TAG"
echo "stderr-note-$AGH_HOOK_ROUND" >&2
printf "run-%s\n" "$AGH_HOOK_ROUND" >> "{}"
"#,
            log_file.display()
        ),
    );

    let agh_dir = repo.agh_dir();
    fs::create_dir_all(&agh_dir).expect("create .git/agh");
    let hooks_toml = format!(
        r#"
[[on_pr_opened]]
name = "pr-reviewer"
command = "{}"
mode = "sync"

[on_pr_opened.env]
STATIC_TAG = "from-toml"
"#,
        script_path.display()
    );
    fs::write(HookEngine::hooks_config_path(&repo), hooks_toml).expect("write hooks.toml");

    let engine = HookEngine::load_from_repo(&repo).expect("load_from_repo");
    assert_eq!(engine.config().max_rounds, 3);

    // Rounds 1, 2, 3 must execute the sync hook and pass all env vars.
    for expected_round in 1..=3 {
        let outcome = engine
            .dispatch(
                HookEvent::OnPrOpened,
                "pr-42",
                [("AGH_PR_BRANCH", "feat/demo")],
            )
            .expect("dispatch");

        match outcome {
            HookOutcome::Executed {
                entity_id,
                round,
                max_rounds,
                results,
            } => {
                assert_eq!(entity_id, "pr-42");
                assert_eq!(round, expected_round);
                assert_eq!(max_rounds, 3);
                assert_eq!(results.len(), 1);
                match &results[0] {
                    HookRunResult::Sync(sync_res) => {
                        assert!(sync_res.success);
                        assert_eq!(sync_res.exit_code, Some(0));
                        assert_eq!(sync_res.hook_name.as_deref(), Some("pr-reviewer"));
                        assert!(
                            sync_res.stdout.contains(&format!(
                                "event=on_pr_opened entity=pr-42 round={expected_round} max=3 pr_branch=feat/demo static=from-toml"
                            )),
                            "unexpected stdout: {}",
                            sync_res.stdout
                        );
                        assert!(
                            sync_res
                                .stderr
                                .contains(&format!("stderr-note-{expected_round}")),
                            "unexpected stderr: {}",
                            sync_res.stderr
                        );
                    }
                    other => panic!("expected Sync result, got {other:?}"),
                }
            }
            other => panic!("expected Executed on round {expected_round}, got {other:?}"),
        }
    }

    // Round 4 must trip the max_rounds circuit breaker and refuse to spawn.
    let escalated = engine
        .dispatch(
            HookEvent::OnPrOpened,
            "pr-42",
            [("AGH_PR_BRANCH", "feat/demo")],
        )
        .expect("dispatch round 4");
    assert_eq!(
        escalated,
        HookOutcome::EscalatedToHuman {
            entity_id: "pr-42".to_string(),
            rounds: 4,
            max_rounds: 3,
        }
    );

    // Verify persisted rounds file exists and script ran strictly 3 times (never on round 4).
    assert!(engine.rounds_file_path().exists());
    assert_eq!(
        engine
            .round_count(HookEvent::OnPrOpened, "pr-42")
            .expect("round_count"),
        3
    );
    let invocations = fs::read_to_string(&log_file).expect("read invocation log");
    let lines: Vec<&str> = invocations.lines().collect();
    assert_eq!(lines, vec!["run-1", "run-2", "run-3"]);

    // Another entity ID maintains an independent round budget.
    let other_pr = engine
        .dispatch(
            HookEvent::OnPrOpened,
            "pr-99",
            [("AGH_PR_BRANCH", "feat/other")],
        )
        .expect("dispatch pr-99");
    assert!(matches!(
        other_pr,
        HookOutcome::Executed {
            round: 1,
            max_rounds: 3,
            ..
        }
    ));

    // Resetting rounds allows execution again after human intervention.
    engine
        .reset_rounds(HookEvent::OnPrOpened, "pr-42")
        .expect("reset_rounds");
    assert_eq!(
        engine
            .round_count(HookEvent::OnPrOpened, "pr-42")
            .expect("round_count after reset"),
        0
    );
    let after_reset = engine
        .dispatch(
            HookEvent::OnPrOpened,
            "pr-42",
            [("AGH_PR_BRANCH", "feat/demo")],
        )
        .expect("dispatch after reset");
    assert!(matches!(
        after_reset,
        HookOutcome::Executed { round: 1, .. }
    ));
}

#[test]
fn async_hook_spawns_without_blocking() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let script_path = tmp.path().join("slow_bg_hook.sh");
    write_executable_script(&script_path, "#!/bin/sh\nsleep 2\n");

    let agh_dir = repo.agh_dir();
    fs::create_dir_all(&agh_dir).expect("create .git/agh");
    let hooks_toml = format!(
        r#"
[[hooks]]
name = "bg-worker"
event = "on_review_submitted"
command = "{}"
mode = "async"
"#,
        script_path.display()
    );
    fs::write(HookEngine::hooks_config_path(&repo), hooks_toml).expect("write hooks.toml");

    let engine = HookEngine::load_from_repo(&repo).expect("load_from_repo");
    let start = Instant::now();
    let outcome = engine
        .dispatch(
            HookEvent::OnReviewSubmitted,
            "pr-7",
            [("REVIEWER", "agent-b")],
        )
        .expect("dispatch async");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "async hook blocked caller for {elapsed:?}"
    );
    match outcome {
        HookOutcome::Executed {
            entity_id,
            round,
            max_rounds,
            results,
        } => {
            assert_eq!(entity_id, "pr-7");
            assert_eq!(round, 1);
            assert_eq!(max_rounds, 3);
            assert_eq!(results.len(), 1);
            match &results[0] {
                HookRunResult::Async(spawned) => {
                    assert_eq!(spawned.hook_name.as_deref(), Some("bg-worker"));
                    assert!(spawned.pid > 0);
                }
                other => panic!("expected Async result, got {other:?}"),
            }
        }
        other => panic!("expected Executed, got {other:?}"),
    }
}
