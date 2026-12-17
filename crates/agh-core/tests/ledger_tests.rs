use agh_core::error::AghError;
use agh_core::git_exec::init_test_repo;
use agh_core::ledger::{
    AddCommentInput, AddReviewInput, CreateIssueInput, CreatePrInput, EditIssueInput, Ledger,
    REF_COUNTERS,
};
use agh_core::types::{IssueState, PrState, ReviewDecision};
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};

#[test]
fn issue_lifecycle_roundtrip_and_trailers() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let ledger = Ledger::new(repo.clone());

    // Create issue #1
    let created = ledger
        .create_issue(CreateIssueInput {
            title: "Implement ledger engine".to_string(),
            body: "Store events under refs/agh/*".to_string(),
            author: "alice".to_string(),
            labels: vec!["phase-1".to_string()],
            assignees: vec!["bob".to_string()],
            upstream_number: Some(6),
        })
        .expect("create_issue");

    assert_eq!(created.number, 1);
    assert_eq!(created.state, IssueState::Open);
    assert_eq!(created.author, "alice");
    assert_eq!(created.upstream_number, Some(6));
    assert_eq!(created.labels, vec!["phase-1"]);
    assert_eq!(created.assignees, vec!["bob"]);
    assert!(created.comments.is_empty());

    // Edit issue #1
    let edited = ledger
        .edit_issue(
            1,
            EditIssueInput {
                actor: "bob".to_string(),
                title: Some("Implement Git-object ledger engine".to_string()),
                body: None,
                labels: Some(vec!["phase-1".to_string(), "core".to_string()]),
                assignees: None,
            },
        )
        .expect("edit_issue");
    assert_eq!(edited.title, "Implement Git-object ledger engine");
    assert_eq!(edited.body, "Store events under refs/agh/*");
    assert_eq!(edited.labels, vec!["phase-1", "core"]);
    assert_eq!(edited.assignees, vec!["bob"]);

    // Add comment
    let commented = ledger
        .add_issue_comment(
            1,
            AddCommentInput {
                author: "carol".to_string(),
                body: "Looks good, please add concurrency tests.".to_string(),
                path: None,
                line: None,
            },
        )
        .expect("add_issue_comment");
    assert_eq!(commented.comments.len(), 1);
    assert_eq!(commented.comments[0].id, 1);
    assert_eq!(commented.comments[0].author, "carol");

    // Close and verify state filter
    let closed = ledger
        .set_issue_state(1, IssueState::Closed, "alice")
        .expect("set_issue_state closed");
    assert_eq!(closed.state, IssueState::Closed);

    // Create a second issue (remains Open)
    let second = ledger
        .create_issue(CreateIssueInput {
            title: "Follow-up index cache".to_string(),
            body: "Add redb index".to_string(),
            author: "dave".to_string(),
            ..Default::default()
        })
        .expect("create second issue");
    assert_eq!(second.number, 2);

    // Verify get & list filtering
    let fetched = ledger.get_issue(1).expect("get_issue");
    assert_eq!(fetched, closed);

    let all = ledger.list_issues(None).expect("list all");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].number, 1);
    assert_eq!(all[1].number, 2);

    let open_only = ledger
        .list_issues(Some(IssueState::Open))
        .expect("list open");
    assert_eq!(open_only.len(), 1);
    assert_eq!(open_only[0].number, 2);

    let closed_only = ledger
        .list_issues(Some(IssueState::Closed))
        .expect("list closed");
    assert_eq!(closed_only.len(), 1);
    assert_eq!(closed_only[0].number, 1);

    // Verify event chain length (Created + Edited + Commented + StateChanged = 4)
    let events = ledger.issue_events(1).expect("issue_events");
    assert_eq!(events.len(), 4);

    // Verify Git commit trailers on refs/agh/issues/1
    let tip_msg = repo
        .run(&["log", "-1", "--format=%B", &Ledger::issue_ref(1)])
        .expect("git log issue ref");
    assert!(tip_msg.contains("Agh-Event: issue.state_changed"));
    assert!(tip_msg.contains("Agh-Actor: alice"));
    assert!(tip_msg.contains("Agh-State: CLOSED"));
    assert!(tip_msg.contains("Agh-Entity: issue/1"));

    // NotFound & validation errors
    assert!(matches!(
        ledger.get_issue(999),
        Err(AghError::NotFound { .. })
    ));
    assert!(matches!(
        ledger.create_issue(CreateIssueInput {
            title: "   ".to_string(),
            ..Default::default()
        }),
        Err(AghError::InvalidArgument(_))
    ));
}

#[test]
fn pr_lifecycle_roundtrip_and_trailers() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let ledger = Ledger::new(repo.clone());

    let head_oid = repo.rev_parse_opt("HEAD").expect("HEAD oid");

    // Create PR #1
    let pr1 = ledger
        .create_pr(CreatePrInput {
            title: "feat(core): ledger engine".to_string(),
            body: "Closes #6".to_string(),
            author: "agent-1".to_string(),
            base_branch: "main".to_string(),
            head_branch: "feat/phase-1-2-ledger".to_string(),
            base_oid: Some(head_oid.clone()),
            head_oid: Some(head_oid.clone()),
            worktree_path: Some("/tmp/wt-1".to_string()),
            linked_issue: Some(6),
            labels: vec!["swarm".to_string()],
        })
        .expect("create_pr");
    assert_eq!(pr1.number, 1);
    assert_eq!(pr1.state, PrState::Open);
    assert_eq!(pr1.linked_issue, Some(6));

    // Create PR #2 to serve as conflict peer
    let pr2 = ledger
        .create_pr(CreatePrInput {
            title: "feat(core): parallel PR".to_string(),
            body: "Touches overlapping scope".to_string(),
            author: "agent-2".to_string(),
            base_branch: "main".to_string(),
            head_branch: "feat/parallel".to_string(),
            ..Default::default()
        })
        .expect("create_pr 2");
    assert_eq!(pr2.number, 2);

    // Add PR comment
    let with_comment = ledger
        .add_pr_comment(
            1,
            AddCommentInput {
                author: "reviewer-1".to_string(),
                body: "Consider CAS ref updates".to_string(),
                path: Some("crates/agh-core/src/ledger.rs".to_string()),
                line: Some(42),
            },
        )
        .expect("add_pr_comment");
    assert_eq!(with_comment.comments.len(), 1);
    assert_eq!(
        with_comment.comments[0].path.as_deref(),
        Some("crates/agh-core/src/ledger.rs")
    );
    assert_eq!(with_comment.comments[0].line, Some(42));

    // Add PR review with inline comment
    let with_review = ledger
        .add_pr_review(
            1,
            AddReviewInput {
                author: "reviewer-2".to_string(),
                decision: ReviewDecision::Approved,
                body: "LGTM!".to_string(),
                inline_comments: vec![AddCommentInput {
                    author: "reviewer-2".to_string(),
                    body: "Clean lock ordering.".to_string(),
                    path: Some("crates/agh-core/src/ledger.rs".to_string()),
                    line: Some(120),
                }],
            },
        )
        .expect("add_pr_review");
    assert_eq!(with_review.reviews.len(), 1);
    assert_eq!(with_review.reviews[0].id, 1);
    assert_eq!(with_review.reviews[0].decision, ReviewDecision::Approved);
    assert_eq!(with_review.reviews[0].inline_comments.len(), 1);

    // Set conflict peers (should dedup, sort, and drop self #1)
    let with_peers = ledger
        .set_pr_conflict_peers(1, vec![3, 1, 2, 2], "verify-bot")
        .expect("set_pr_conflict_peers");
    assert_eq!(with_peers.conflict_peers, vec![2, 3]);

    // Merge PR #1
    let merged = ledger
        .set_pr_state(1, PrState::Merged, "maintainer")
        .expect("set_pr_state merged");
    assert_eq!(merged.state, PrState::Merged);

    // Verify get & list
    let fetched = ledger.get_pr(1).expect("get_pr");
    assert_eq!(fetched, merged);

    let open_prs = ledger.list_prs(Some(PrState::Open)).expect("list open prs");
    assert_eq!(open_prs.len(), 1);
    assert_eq!(open_prs[0].number, 2);

    let merged_prs = ledger
        .list_prs(Some(PrState::Merged))
        .expect("list merged prs");
    assert_eq!(merged_prs.len(), 1);
    assert_eq!(merged_prs[0].number, 1);

    // Verify event chain & trailers
    let events = ledger.pr_events(1).expect("pr_events");
    assert_eq!(events.len(), 5);

    let tip_msg = repo
        .run(&["log", "-1", "--format=%B", &Ledger::pr_ref(1)])
        .expect("git log pr ref");
    assert!(tip_msg.contains("Agh-Event: pr.state_changed"));
    assert!(tip_msg.contains("Agh-Actor: maintainer"));
    assert!(tip_msg.contains("Agh-State: MERGED"));
    assert!(tip_msg.contains("Agh-Entity: pr/1"));

    assert!(matches!(ledger.get_pr(404), Err(AghError::NotFound { .. })));
}

#[test]
fn git_workspace_stays_completely_clean_zero_pollution() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let ledger = Ledger::new(repo.clone());

    let issue = ledger
        .create_issue(CreateIssueInput {
            title: "Zero pollution check".to_string(),
            body: "Must not touch working tree or branches".to_string(),
            author: "agent".to_string(),
            ..Default::default()
        })
        .expect("create_issue");
    ledger
        .add_issue_comment(
            issue.number,
            AddCommentInput {
                author: "agent".to_string(),
                body: "comment".to_string(),
                ..Default::default()
            },
        )
        .expect("add_issue_comment");
    let pr = ledger
        .create_pr(CreatePrInput {
            title: "Zero pollution PR".to_string(),
            body: "body".to_string(),
            author: "agent".to_string(),
            base_branch: "main".to_string(),
            head_branch: "feat/clean".to_string(),
            ..Default::default()
        })
        .expect("create_pr");
    ledger
        .set_pr_state(pr.number, PrState::Closed, "agent")
        .expect("close pr");

    // 1. git status must be completely clean
    let status = repo.run(&["status", "--porcelain"]).expect("git status");
    assert!(
        status.trim().is_empty(),
        "expected clean git status, got: {status}"
    );

    // 2. git log --oneline on main must have only the 1 initial commit
    let log = repo.run(&["log", "--oneline"]).expect("git log");
    assert_eq!(
        log.lines().count(),
        1,
        "expected 1 commit on main, got: {log}"
    );

    // 3. git branch must only list main
    let branches = repo.run(&["branch"]).expect("git branch");
    let branch_lines: Vec<&str> = branches.lines().map(str::trim).collect();
    assert_eq!(branch_lines, vec!["* main"]);

    // 4. refs/agh/meta/counters exists under refs/agh/*
    assert!(repo.rev_parse_opt(REF_COUNTERS).is_some());
}

#[test]
fn concurrent_16_threads_create_issues_unique_monotonic_ids() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let ledger = Arc::new(Ledger::new(repo.clone()));

    const WORKERS: usize = 16;
    let barrier = Arc::new(Barrier::new(WORKERS));

    let mut handles = Vec::with_capacity(WORKERS);
    for idx in 0..WORKERS {
        let ledger = Arc::clone(&ledger);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            ledger
                .create_issue(CreateIssueInput {
                    title: format!("Concurrent issue from worker {idx}"),
                    body: format!("Payload from worker {idx}"),
                    author: format!("worker-{idx}"),
                    labels: vec!["concurrent".to_string()],
                    ..Default::default()
                })
                .expect("concurrent create_issue")
        }));
    }

    let mut ids = BTreeSet::new();
    for handle in handles {
        let issue = handle.join().expect("worker thread panicked");
        assert!(
            ids.insert(issue.number),
            "duplicate issue number allocated: {}",
            issue.number
        );
    }

    let expected: BTreeSet<u64> = (1..=WORKERS as u64).collect();
    assert_eq!(ids, expected);

    let counters = ledger.counters().expect("counters");
    assert_eq!(counters.last_issue_number, WORKERS as u64);

    let all_issues = ledger.list_issues(None).expect("list_issues");
    assert_eq!(all_issues.len(), WORKERS);
    for (i, issue) in all_issues.iter().enumerate() {
        assert_eq!(issue.number, (i + 1) as u64);
    }

    // Also verify 8 concurrent comments on the same issue #1 do not lose updates
    const COMMENTERS: usize = 8;
    let comment_barrier = Arc::new(Barrier::new(COMMENTERS));
    let mut comment_handles = Vec::with_capacity(COMMENTERS);
    for idx in 0..COMMENTERS {
        let ledger = Arc::clone(&ledger);
        let barrier = Arc::clone(&comment_barrier);
        comment_handles.push(std::thread::spawn(move || {
            barrier.wait();
            ledger
                .add_issue_comment(
                    1,
                    AddCommentInput {
                        author: format!("commenter-{idx}"),
                        body: format!("Concurrent comment {idx}"),
                        ..Default::default()
                    },
                )
                .expect("concurrent add_issue_comment")
        }));
    }
    for handle in comment_handles {
        handle.join().expect("commenter thread panicked");
    }

    let issue_1 = ledger.get_issue(1).expect("get_issue 1");
    assert_eq!(issue_1.comments.len(), COMMENTERS);
    let comment_ids: BTreeSet<u64> = issue_1.comments.iter().map(|c| c.id).collect();
    let expected_comment_ids: BTreeSet<u64> = (1..=COMMENTERS as u64).collect();
    assert_eq!(comment_ids, expected_comment_ids);
}
