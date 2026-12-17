use agh_core::AghError;
use agh_core::context::ContextStore;
use agh_core::git_exec::{init_test_repo, validate_git_ref_arg};
use agh_core::hooks::{HookEngine, HookEvent, HookOutcome, HookRunResult};
use std::collections::BTreeMap;
use std::fs;

#[test]
fn validate_git_ref_arg_rejects_option_injection_and_control_chars() {
    for bad in [
        "",
        "-foo",
        "--output=/tmp/x",
        "-",
        "refs/heads/a\nb",
        "refs/heads/a\0b",
        "refs/heads/a\rb",
        "refs/heads/a\tb",
        "refs/heads/a\x1fb",
        "refs/heads/a\x7fb",
    ] {
        let err = validate_git_ref_arg(bad).unwrap_err();
        assert!(
            matches!(err, AghError::InvalidArgument(_)),
            "expected InvalidArgument for {bad:?}, got {err:?}"
        );
    }

    for good in ["main", "HEAD", "refs/heads/feat/security-1", "deadbeef"] {
        assert!(
            validate_git_ref_arg(good).is_ok(),
            "expected ok for {good:?}"
        );
    }
}

#[test]
fn git_plumbing_methods_reject_leading_dash_arguments() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let head_oid = repo.rev_parse_opt("HEAD").expect("HEAD oid");

    assert_eq!(repo.rev_parse_opt("-foo"), None);
    assert_eq!(repo.rev_parse_opt("--output=/tmp/x"), None);
    assert_eq!(repo.rev_parse_opt("HEAD\n--all"), None);

    assert!(matches!(
        repo.cat_file("--batch"),
        Err(AghError::InvalidArgument(_))
    ));
    assert!(matches!(
        repo.commit_tree("-m", None, "msg"),
        Err(AghError::InvalidArgument(_))
    ));
    assert!(matches!(
        repo.commit_tree(&head_oid, Some("-p"), "msg"),
        Err(AghError::InvalidArgument(_))
    ));
    assert!(matches!(
        repo.update_ref("-d", &head_oid, None),
        Err(AghError::InvalidArgument(_))
    ));
    assert!(matches!(
        repo.update_ref("refs/agh/test/a", "-x", None),
        Err(AghError::InvalidArgument(_))
    ));
    assert!(matches!(
        repo.list_refs("--format=evil"),
        Err(AghError::InvalidArgument(_))
    ));
}

#[test]
fn write_single_file_tree_rejects_traversal_and_control_names() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let blob_oid = repo.write_blob(b"hello").expect("write_blob");

    for bad in [
        "", ".", "..", "../evil", "a/b", "a\\b", "a\nb", "a\rb", "a\tb", "a\0b",
    ] {
        let err = repo.write_single_file_tree(bad, &blob_oid).unwrap_err();
        assert!(
            matches!(err, AghError::InvalidArgument(_)),
            "expected InvalidArgument for {bad:?}, got {err:?}"
        );
    }

    let valid_tree = repo
        .write_single_file_tree("checkpoint.json", &blob_oid)
        .expect("valid single file tree");
    assert_eq!(valid_tree.len(), 40);
}

#[test]
fn context_store_rejects_leading_dash_and_control_branches() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let store = ContextStore::new(repo);

    for bad in ["-evil", "--detach", "main\nfoo", "main\0bar"] {
        assert!(matches!(
            store.checkpoint(bad, "roadmap", "summary", "trace", None),
            Err(AghError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.rewind(bad, "cp-12345678"),
            Err(AghError::InvalidArgument(_))
        ));
    }
}

#[test]
fn hook_engine_prevents_env_spoofing_and_strips_loader_injection_keys() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let agh_dir = repo.agh_dir();
    fs::create_dir_all(&agh_dir).expect("create agh dir");

    let hooks_toml = r#"
[[on_pr_opened]]
name = "env-check"
command = "sh"
args = ["-c", "printf 'EVENT=%s|ROOT=%s|ROUND=%s|PRELOAD=%s|BASH_ENV=%s|SAFE=%s' \"$AGH_HOOK_EVENT\" \"$AGH_REPO_ROOT\" \"$AGH_HOOK_ROUND\" \"${LD_PRELOAD:-}\" \"${BASH_ENV:-}\" \"${SAFE_VAR:-}\""]
mode = "sync"

[on_pr_opened.env]
AGH_HOOK_EVENT = "spoofed_event"
AGH_REPO_ROOT = "/tmp/spoofed"
AGH_HOOK_ROUND = "999"
LD_PRELOAD = "/tmp/evil.so"
LD_LIBRARY_PATH = "/tmp/evil_lib"
DYLD_INSERT_LIBRARIES = "/tmp/evil.dylib"
BASH_ENV = "/tmp/evil.sh"
ENV = "/tmp/evil_env.sh"
SAFE_VAR = "allowed"
"#;
    fs::write(HookEngine::hooks_config_path(&repo), hooks_toml).expect("write hooks.toml");

    let engine = HookEngine::load_from_repo(&repo).expect("load hooks");
    let mut caller_env = BTreeMap::new();
    caller_env.insert("AGH_HOOK_EVENT", "caller_spoofed");
    let outcome = engine
        .dispatch(HookEvent::OnPrOpened, "pr-42", caller_env)
        .expect("dispatch");

    let HookOutcome::Executed { results, .. } = outcome else {
        panic!("expected Executed outcome, got {outcome:?}");
    };
    let [HookRunResult::Sync(sync_res)] = results.as_slice() else {
        panic!("expected single sync result, got {results:?}");
    };
    assert!(sync_res.success, "stderr: {}", sync_res.stderr);

    let expected_root = repo.root().display().to_string();
    assert!(
        sync_res
            .stdout
            .contains(&format!("EVENT=on_pr_opened|ROOT={expected_root}|ROUND=1|")),
        "unexpected AGH env output: {}",
        sync_res.stdout
    );
    assert!(
        sync_res.stdout.contains("PRELOAD=|"),
        "LD_PRELOAD should be stripped: {}",
        sync_res.stdout
    );
    assert!(
        !sync_res.stdout.contains("/tmp/evil"),
        "blocked loader env values must not be injected: {}",
        sync_res.stdout
    );
    assert!(
        sync_res.stdout.ends_with("|SAFE=allowed"),
        "safe env vars should pass through: {}",
        sync_res.stdout
    );
}

#[test]
fn hook_engine_enforces_sync_timeout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let agh_dir = repo.agh_dir();
    fs::create_dir_all(&agh_dir).expect("create agh dir");

    let hooks_toml = r#"
[[on_issue_created]]
name = "slow-hook"
command = "sh"
args = ["-c", "sleep 5"]
mode = "sync"
timeout_secs = 1
"#;
    fs::write(HookEngine::hooks_config_path(&repo), hooks_toml).expect("write hooks.toml");

    let engine = HookEngine::load_from_repo(&repo).expect("load hooks");
    let outcome = engine
        .dispatch(
            HookEvent::OnIssueCreated,
            "issue-1",
            BTreeMap::<&str, &str>::new(),
        )
        .expect("dispatch");

    let HookOutcome::Executed { results, .. } = outcome else {
        panic!("expected Executed outcome, got {outcome:?}");
    };
    let [HookRunResult::Sync(sync_res)] = results.as_slice() else {
        panic!("expected single sync result, got {results:?}");
    };
    assert!(!sync_res.success);
    assert_eq!(sync_res.exit_code, None);
    assert!(
        sync_res.stderr.contains("timed out"),
        "expected timeout message in stderr, got: {}",
        sync_res.stderr
    );
}
