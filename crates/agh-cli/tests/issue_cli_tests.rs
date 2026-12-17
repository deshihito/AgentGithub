#[path = "../src/cmd_issue.rs"]
mod cmd_issue;

use agh_core::git_exec::init_test_repo;
use agh_core::types::IssueState;
use clap::Parser;
use cmd_issue::{
    InitArgs, IssueArgs, IssueCloseArgs, IssueCommand, IssueCommentArgs, IssueCreateArgs,
    IssueEditArgs, IssueListArgs, IssueReopenArgs, IssueStateFilter, IssueViewArgs, read_issue,
    run_init, run_init_with_args, run_issue,
};
use serde_json::Value;

#[derive(Debug, Parser)]
#[command(name = "agh")]
struct TestCli {
    #[command(subcommand)]
    cmd: TestTopCommand,
}

#[derive(Debug, clap::Subcommand)]
enum TestTopCommand {
    Init(InitArgs),
    Issue(IssueArgs),
}

#[test]
fn test_run_init_creates_config_and_keeps_worktree_clean() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let msg = run_init(&repo).expect("run_init");
    assert!(msg.contains("Initialized AgentGithub"));

    let config_path = repo.agh_dir().join("config.toml");
    assert!(config_path.exists(), ".git/agh/config.toml must exist");
    let config_body = std::fs::read_to_string(&config_path).expect("read config.toml");
    assert!(config_body.contains("version = 1"));
    assert!(config_body.contains("default_branch = \"main\""));
    assert!(config_body.contains("ref_prefix = \"refs/agh\""));

    // Metadata ref must be created
    assert!(
        repo.rev_parse_opt("refs/agh/meta/init").is_some(),
        "refs/agh/meta/init must exist"
    );

    // Idempotent second call
    let msg2 = run_init(&repo).expect("second run_init");
    assert!(msg2.contains("already initialized"));

    // Force overwrite with custom default branch
    let msg3 = run_init_with_args(
        &repo,
        &InitArgs {
            default_branch: Some("develop".to_string()),
            force: true,
        },
    )
    .expect("forced run_init");
    assert!(msg3.contains("develop"));
    let updated_config = std::fs::read_to_string(&config_path).expect("read updated config");
    assert!(updated_config.contains("default_branch = \"develop\""));

    // Working tree and main branch history must remain completely clean
    let status = repo.run(&["status", "--porcelain"]).expect("git status");
    assert!(status.trim().is_empty(), "working tree must stay clean");
    let log = repo.run(&["log", "--oneline"]).expect("git log");
    assert_eq!(log.lines().count(), 1);
}

#[test]
fn test_full_offline_issue_lifecycle_and_clean_worktree() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    run_init(&repo).expect("run_init");

    // 1. Create two issues
    let out1 = run_issue(
        &repo,
        &IssueCommand::Create(IssueCreateArgs {
            title: "Fix git ref CAS race".to_string(),
            body: "Concurrent writers should retry on CAS failure.".to_string(),
            labels: vec!["bug".to_string(), "p1".to_string()],
            assignees: vec!["alice".to_string()],
        }),
    )
    .expect("create issue 1");
    assert!(out1.contains("#1"));

    let out2 = run_issue(
        &repo,
        &IssueCommand::Create(IssueCreateArgs {
            title: "Add MCP schema docs".to_string(),
            body: "Document tool parameters.".to_string(),
            labels: vec!["docs".to_string()],
            assignees: vec!["bob".to_string()],
        }),
    )
    .expect("create issue 2");
    assert!(out2.contains("#2"));

    // 2. List open issues & filter by label
    let list_open = run_issue(
        &repo,
        &IssueCommand::List(IssueListArgs {
            state: IssueStateFilter::Open,
            labels: vec![],
            json: None,
        }),
    )
    .expect("list open");
    assert!(list_open.contains("#1"));
    assert!(list_open.contains("#2"));

    let list_bug = run_issue(
        &repo,
        &IssueCommand::List(IssueListArgs {
            state: IssueStateFilter::Open,
            labels: vec!["bug".to_string()],
            json: None,
        }),
    )
    .expect("list bug");
    assert!(list_bug.contains("#1"));
    assert!(!list_bug.contains("#2"));

    // 3. View issue #1
    let view1 = run_issue(
        &repo,
        &IssueCommand::View(IssueViewArgs {
            number: 1,
            comments: false,
            json: None,
        }),
    )
    .expect("view #1");
    assert!(view1.contains("Fix git ref CAS race"));
    assert!(view1.contains("OPEN"));
    assert!(view1.contains("alice"));

    // 4. Comment on issue #1 and view with --comments
    let comment_out = run_issue(
        &repo,
        &IssueCommand::Comment(IssueCommentArgs {
            number: 1,
            body: "Reproduced locally with 8 parallel workers.".to_string(),
        }),
    )
    .expect("comment #1");
    assert!(comment_out.contains("comment #1"));

    let view1_comments = run_issue(
        &repo,
        &IssueCommand::View(IssueViewArgs {
            number: 1,
            comments: true,
            json: None,
        }),
    )
    .expect("view #1 --comments");
    assert!(view1_comments.contains("Reproduced locally with 8 parallel workers."));

    // 5. Edit issue #1 (--title, --body, --add-label)
    let edit_out = run_issue(
        &repo,
        &IssueCommand::Edit(IssueEditArgs {
            number: 1,
            title: Some("Fix git ref CAS contention".to_string()),
            body: Some("Updated reproduction details.".to_string()),
            add_labels: vec!["concurrency".to_string(), "bug".to_string()],
        }),
    )
    .expect("edit #1");
    assert!(edit_out.contains("Updated issue #1"));

    let edited = read_issue(&repo, 1).expect("read #1 after edit");
    assert_eq!(edited.title, "Fix git ref CAS contention");
    assert_eq!(edited.body, "Updated reproduction details.");
    assert_eq!(edited.labels, vec!["bug", "p1", "concurrency"]);

    // 6. Close issue #1 with --reason and verify state filter + commit trailer
    let close_out = run_issue(
        &repo,
        &IssueCommand::Close(IssueCloseArgs {
            number: 1,
            reason: Some("completed".to_string()),
        }),
    )
    .expect("close #1");
    assert!(close_out.contains("Closed issue #1"));
    assert!(close_out.contains("completed"));

    let commit_msg = repo
        .run(&["log", "-1", "--format=%B", "refs/agh/issues/1"])
        .expect("git log issue ref");
    assert!(commit_msg.contains("Agh-Event: issue.closed"));
    assert!(commit_msg.contains("Agh-Close-Reason: completed"));

    let list_closed = run_issue(
        &repo,
        &IssueCommand::List(IssueListArgs {
            state: IssueStateFilter::Closed,
            labels: vec![],
            json: None,
        }),
    )
    .expect("list closed");
    assert!(list_closed.contains("#1"));
    assert!(!list_closed.contains("#2"));

    let list_all = run_issue(
        &repo,
        &IssueCommand::List(IssueListArgs {
            state: IssueStateFilter::All,
            labels: vec![],
            json: None,
        }),
    )
    .expect("list all");
    assert!(list_all.contains("#1"));
    assert!(list_all.contains("#2"));

    // 7. Reopen issue #1
    let reopen_out =
        run_issue(&repo, &IssueCommand::Reopen(IssueReopenArgs { number: 1 })).expect("reopen #1");
    assert!(reopen_out.contains("Reopened issue #1"));

    let reopened = read_issue(&repo, 1).expect("read #1 after reopen");
    assert_eq!(reopened.state, IssueState::Open);

    // Verify git commit history on refs/agh/issues/1 tracked every mutation
    let issue_history = repo
        .run(&["rev-list", "--count", "refs/agh/issues/1"])
        .expect("rev-list count");
    assert_eq!(issue_history.trim(), "5"); // create, comment, edit, close, reopen

    // Verify git working tree stays completely clean
    let status = repo.run(&["status", "--porcelain"]).expect("git status");
    assert!(
        status.trim().is_empty(),
        "git status --porcelain must remain empty, got: {status}"
    );
}

#[test]
fn test_json_field_projection_for_list_and_view() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    run_init(&repo).expect("run_init");

    run_issue(
        &repo,
        &IssueCommand::Create(IssueCreateArgs {
            title: "JSON projection check".to_string(),
            body: "Detailed body text".to_string(),
            labels: vec!["cli".to_string(), "gh-compat".to_string()],
            assignees: vec!["agent-1".to_string()],
        }),
    )
    .expect("create issue");

    run_issue(
        &repo,
        &IssueCommand::Comment(IssueCommentArgs {
            number: 1,
            body: "First comment".to_string(),
        }),
    )
    .expect("comment issue");

    // List --json with subset of fields
    let list_json_str = run_issue(
        &repo,
        &IssueCommand::List(IssueListArgs {
            state: IssueStateFilter::Open,
            labels: vec![],
            json: Some("number,title,state".to_string()),
        }),
    )
    .expect("list --json");

    let list_json: Value = serde_json::from_str(&list_json_str).expect("parse list json");
    let arr = list_json.as_array().expect("json array");
    assert_eq!(arr.len(), 1);
    let obj = arr[0].as_object().expect("json object");
    assert_eq!(obj.len(), 3);
    assert_eq!(obj.get("number").and_then(Value::as_u64), Some(1));
    assert_eq!(
        obj.get("title").and_then(Value::as_str),
        Some("JSON projection check")
    );
    assert_eq!(obj.get("state").and_then(Value::as_str), Some("OPEN"));
    assert!(!obj.contains_key("body"));
    assert!(!obj.contains_key("comments"));

    // View --json with all gh-compatible keys
    let view_json_str = run_issue(
        &repo,
        &IssueCommand::View(IssueViewArgs {
            number: 1,
            comments: false,
            json: Some("number,title,state,body,labels,assignees,comments".to_string()),
        }),
    )
    .expect("view --json");

    let view_json: Value = serde_json::from_str(&view_json_str).expect("parse view json");
    let vobj = view_json.as_object().expect("view json object");
    assert_eq!(vobj.len(), 7);
    assert_eq!(
        vobj.get("body").and_then(Value::as_str),
        Some("Detailed body text")
    );
    assert_eq!(
        vobj.get("labels").and_then(Value::as_array).map(Vec::len),
        Some(2)
    );
    assert_eq!(
        vobj.get("assignees")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    let comments = vobj
        .get("comments")
        .and_then(Value::as_array)
        .expect("comments array");
    assert_eq!(comments.len(), 1);
    assert_eq!(
        comments[0].get("body").and_then(Value::as_str),
        Some("First comment")
    );

    // Unknown --json field must fail cleanly
    let err = run_issue(
        &repo,
        &IssueCommand::View(IssueViewArgs {
            number: 1,
            comments: false,
            json: Some("number,nonexistent_field".to_string()),
        }),
    )
    .expect_err("unknown json field must error");
    assert!(err.to_string().contains("nonexistent_field"));

    let status = repo.run(&["status", "--porcelain"]).expect("git status");
    assert!(status.trim().is_empty());
}

#[test]
fn test_clap_gh_compatible_flag_parsing() {
    let parsed_init = TestCli::try_parse_from(["agh", "init"]).expect("parse init");
    assert!(matches!(parsed_init.cmd, TestTopCommand::Init(_)));

    let parsed_create = TestCli::try_parse_from([
        "agh",
        "issue",
        "create",
        "--title",
        "Test",
        "--body",
        "Body",
        "--label",
        "bug,p1",
        "--assignee",
        "alice",
    ])
    .expect("parse create");
    match parsed_create.cmd {
        TestTopCommand::Issue(IssueArgs {
            command: IssueCommand::Create(args),
        }) => {
            assert_eq!(args.title, "Test");
            assert_eq!(args.body, "Body");
            assert_eq!(args.labels, vec!["bug", "p1"]);
            assert_eq!(args.assignees, vec!["alice"]);
        }
        other => panic!("unexpected parsed command: {other:?}"),
    }

    let parsed_list = TestCli::try_parse_from([
        "agh",
        "issue",
        "list",
        "--state",
        "all",
        "--label",
        "bug",
        "--json",
        "number,title",
    ])
    .expect("parse list");
    match parsed_list.cmd {
        TestTopCommand::Issue(IssueArgs {
            command: IssueCommand::List(args),
        }) => {
            assert_eq!(args.state, IssueStateFilter::All);
            assert_eq!(args.labels, vec!["bug"]);
            assert_eq!(args.json.as_deref(), Some("number,title"));
        }
        other => panic!("unexpected parsed command: {other:?}"),
    }

    let parsed_view = TestCli::try_parse_from([
        "agh",
        "issue",
        "view",
        "42",
        "--comments",
        "--json",
        "number,comments",
    ])
    .expect("parse view");
    assert!(matches!(
        parsed_view.cmd,
        TestTopCommand::Issue(IssueArgs {
            command: IssueCommand::View(IssueViewArgs {
                number: 42,
                comments: true,
                ..
            })
        })
    ));

    let parsed_edit = TestCli::try_parse_from([
        "agh",
        "issue",
        "edit",
        "42",
        "--title",
        "New",
        "--body",
        "Body",
        "--add-label",
        "triaged",
    ])
    .expect("parse edit");
    assert!(matches!(
        parsed_edit.cmd,
        TestTopCommand::Issue(IssueArgs {
            command: IssueCommand::Edit(IssueEditArgs { number: 42, .. })
        })
    ));

    let parsed_close =
        TestCli::try_parse_from(["agh", "issue", "close", "42", "--reason", "not planned"])
            .expect("parse close");
    assert!(matches!(
        parsed_close.cmd,
        TestTopCommand::Issue(IssueArgs {
            command: IssueCommand::Close(IssueCloseArgs {
                number: 42,
                reason: Some(_),
            })
        })
    ));

    let parsed_reopen =
        TestCli::try_parse_from(["agh", "issue", "reopen", "42"]).expect("parse reopen");
    assert!(matches!(
        parsed_reopen.cmd,
        TestTopCommand::Issue(IssueArgs {
            command: IssueCommand::Reopen(IssueReopenArgs { number: 42 })
        })
    ));
}
