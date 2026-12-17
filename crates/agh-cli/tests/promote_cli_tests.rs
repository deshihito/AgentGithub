#[path = "../src/cmd_promote.rs"]
mod cmd_promote;

use agh_core::error::Result;
use agh_core::git_exec::{GitRepo, init_test_repo};
use agh_core::types::{Issue, IssueState, PrReview, PrState, PullRequest, ReviewDecision};
use cmd_promote::{
    CreateUpstreamPrRequest, CreatedUpstreamPr, GhBridge, IssueStateFilter, PromoteOptions,
    UpstreamIssue, VerificationSummary, format_promotion_plan_preview, list_local_issues,
    parse_pr_number_from_url, promote_local_pr, read_local_issue, sync_upstream_issues,
    write_local_issue, write_local_pr,
};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

struct MockGhBridge {
    issues: Mutex<Vec<UpstreamIssue>>,
    created_prs: Mutex<Vec<CreateUpstreamPrRequest>>,
    next_pr_number: Mutex<u64>,
}

impl MockGhBridge {
    fn new(issues: Vec<UpstreamIssue>) -> Self {
        Self {
            issues: Mutex::new(issues),
            created_prs: Mutex::new(Vec::new()),
            next_pr_number: Mutex::new(100),
        }
    }

    fn set_issues(&self, issues: Vec<UpstreamIssue>) {
        *self.issues.lock().expect("lock issues") = issues;
    }

    fn recorded_prs(&self) -> Vec<CreateUpstreamPrRequest> {
        self.created_prs.lock().expect("lock created_prs").clone()
    }
}

impl GhBridge for MockGhBridge {
    fn list_upstream_issues(&self, state_filter: IssueStateFilter) -> Result<Vec<UpstreamIssue>> {
        let issues = self.issues.lock().expect("lock issues");
        Ok(issues
            .iter()
            .filter(|i| state_filter.matches(i.state))
            .cloned()
            .collect())
    }

    fn create_upstream_pr(&self, request: &CreateUpstreamPrRequest) -> Result<CreatedUpstreamPr> {
        self.created_prs
            .lock()
            .expect("lock created_prs")
            .push(request.clone());
        let mut num = self.next_pr_number.lock().expect("lock next_pr_number");
        let pr_num = *num;
        *num += 1;
        Ok(CreatedUpstreamPr {
            url: format!("https://github.com/deshihito/AgentGithub/pull/{pr_num}"),
            number: Some(pr_num),
        })
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn setup_repo_with_bare_remote_and_five_commit_pr(
    work_dir: &Path,
    bare_dir: &Path,
) -> (GitRepo, PullRequest) {
    let repo = init_test_repo(work_dir).expect("init_test_repo");

    // Create a real local bare Git remote and push `main` to it.
    run_git(bare_dir, &["init", "--bare", "-b", "main"]);
    let bare_url = bare_dir.to_string_lossy().to_string();
    repo.run(&["remote", "add", "origin", &bare_url])
        .expect("add remote");
    repo.run(&["push", "-u", "origin", "main"])
        .expect("push main");

    let base_oid = repo.rev_parse_opt("refs/heads/main").expect("main oid");

    // Seed a synced upstream issue (#13 -> local issue #1).
    let synced_issue = Issue {
        number: 1,
        title: "Upstream promotion bridge".to_string(),
        body: "Promote local PRs cleanly".to_string(),
        state: IssueState::Open,
        author: "deshihito".to_string(),
        labels: vec!["phase-2".to_string()],
        assignees: vec![],
        comments: vec![],
        upstream_number: Some(13),
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
    };
    write_local_issue(&repo, &synced_issue, "seed synced issue").expect("write_local_issue");

    // Create a noisy 5-commit local trial branch.
    repo.run(&["checkout", "-b", "trial/issue-13"])
        .expect("checkout trial branch");

    let commits = [
        ("src_a.txt", "wip 1\n", "wip: rough prototype"),
        ("src_a.txt", "wip 2\n", "fixup: typo in prototype"),
        ("src_b.txt", "draft helper\n", "wip: add helper"),
        (
            "src_b.txt",
            "clean helper v2\n",
            "review fix: address round 1",
        ),
        (
            "src_a.txt",
            "final clean implementation\n",
            "final polish after tests",
        ),
    ];

    for (file, content, message) in commits {
        std::fs::write(work_dir.join(file), content).expect("write file");
        repo.run(&["add", file]).expect("git add");
        repo.run(&["commit", "-m", message]).expect("git commit");
    }

    let head_oid = repo
        .rev_parse_opt("refs/heads/trial/issue-13")
        .expect("trial head oid");

    // Switch back to main so working tree stays clean.
    repo.run(&["checkout", "main"]).expect("checkout main");

    let pr = PullRequest {
        number: 7,
        title: "feat(cli): add upstream GitHub promotion bridge".to_string(),
        body: "Implements squashed promotion from local trial branches to upstream GitHub."
            .to_string(),
        state: PrState::Open,
        author: "agent-coder".to_string(),
        base_branch: "main".to_string(),
        head_branch: "trial/issue-13".to_string(),
        base_oid: Some(base_oid),
        head_oid: Some(head_oid),
        worktree_path: None,
        linked_issue: Some(1),
        labels: vec!["enhancement".to_string()],
        reviews: vec![
            PrReview {
                id: 1,
                author: "agent-reviewer".to_string(),
                decision: ReviewDecision::ChangesRequested,
                body: "Please clean up helper naming and add dry-run coverage.".to_string(),
                created_at: 1_700_000_100,
                inline_comments: vec![],
            },
            PrReview {
                id: 2,
                author: "agent-reviewer".to_string(),
                decision: ReviewDecision::Approved,
                body: "All checks pass and diff is clean.".to_string(),
                created_at: 1_700_000_200,
                inline_comments: vec![],
            },
        ],
        comments: vec![],
        conflict_peers: vec![],
        created_at: 1_700_000_050,
        updated_at: 1_700_000_200,
    };
    write_local_pr(&repo, &pr, "create local PR #7").expect("write_local_pr");

    (repo, pr)
}

#[test]
fn sync_upstream_issues_is_idempotent_and_preserves_local_issues() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    // Seed a purely local issue #1 (no upstream_number).
    let local_only = Issue {
        number: 1,
        title: "Local scratch task".to_string(),
        body: "Keep me untouched".to_string(),
        state: IssueState::Open,
        author: "local-agent".to_string(),
        labels: vec![],
        assignees: vec![],
        comments: vec![],
        upstream_number: None,
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
    };
    write_local_issue(&repo, &local_only, "local issue").expect("write local issue");

    let bridge = MockGhBridge::new(vec![
        UpstreamIssue {
            number: 13,
            title: "Upstream promotion bridge".to_string(),
            body: "Implement agh promote & agh sync".to_string(),
            state: IssueState::Open,
            author: "deshihito".to_string(),
            labels: vec!["phase-2".to_string()],
            assignees: vec!["deshihito".to_string()],
            url: Some("https://github.com/deshihito/AgentGithub/issues/13".to_string()),
        },
        // Duplicate upstream number in the same batch must be deduplicated.
        UpstreamIssue {
            number: 13,
            title: "Upstream promotion bridge".to_string(),
            body: "Implement agh promote & agh sync".to_string(),
            state: IssueState::Open,
            author: "deshihito".to_string(),
            labels: vec!["phase-2".to_string()],
            assignees: vec!["deshihito".to_string()],
            url: Some("https://github.com/deshihito/AgentGithub/issues/13".to_string()),
        },
        UpstreamIssue {
            number: 14,
            title: "Closed upstream issue".to_string(),
            body: "Already resolved".to_string(),
            state: IssueState::Closed,
            author: "deshihito".to_string(),
            labels: vec![],
            assignees: vec![],
            url: None,
        },
    ]);

    // First sync with Open filter imports only #13 into local #2.
    let first = sync_upstream_issues(&repo, &bridge, IssueStateFilter::Open).expect("first sync");
    assert_eq!(first.fetched, 1);
    assert_eq!(first.created, vec![2]);
    assert!(first.updated.is_empty());
    assert!(first.unchanged.is_empty());

    let imported = read_local_issue(&repo, 2).expect("read local #2");
    assert_eq!(imported.upstream_number, Some(13));
    assert_eq!(imported.title, "Upstream promotion bridge");

    let ref_oid_after_first = repo
        .rev_parse_opt("refs/agh/issues/2")
        .expect("ref oid after first");

    // Second sync with identical data is strictly idempotent (no new commit or duplicate ref).
    let second = sync_upstream_issues(&repo, &bridge, IssueStateFilter::Open).expect("second sync");
    assert_eq!(second.fetched, 1);
    assert!(second.created.is_empty());
    assert!(second.updated.is_empty());
    assert_eq!(second.unchanged, vec![2]);
    assert_eq!(
        repo.rev_parse_opt("refs/agh/issues/2"),
        Some(ref_oid_after_first)
    );

    // Update upstream #13 and sync with All filter -> updates local #2 in place and creates local #3 for #14.
    bridge.set_issues(vec![
        UpstreamIssue {
            number: 13,
            title: "Upstream promotion bridge (revised)".to_string(),
            body: "Updated spec".to_string(),
            state: IssueState::Closed,
            author: "deshihito".to_string(),
            labels: vec!["phase-2".to_string(), "done".to_string()],
            assignees: vec!["deshihito".to_string()],
            url: None,
        },
        UpstreamIssue {
            number: 14,
            title: "Closed upstream issue".to_string(),
            body: "Already resolved".to_string(),
            state: IssueState::Closed,
            author: "deshihito".to_string(),
            labels: vec![],
            assignees: vec![],
            url: None,
        },
    ]);

    let third = sync_upstream_issues(&repo, &bridge, IssueStateFilter::All).expect("third sync");
    assert_eq!(third.fetched, 2);
    assert_eq!(third.created, vec![3]);
    assert_eq!(third.updated, vec![2]);
    assert!(third.unchanged.is_empty());

    let all_local = list_local_issues(&repo).expect("list_local_issues");
    assert_eq!(all_local.len(), 3);
    assert_eq!(all_local[0].number, 1);
    assert_eq!(all_local[0].upstream_number, None);
    assert_eq!(all_local[1].number, 2);
    assert_eq!(all_local[1].upstream_number, Some(13));
    assert_eq!(all_local[1].state, IssueState::Closed);
    assert_eq!(all_local[1].title, "Upstream promotion bridge (revised)");
    assert_eq!(all_local[2].number, 3);
    assert_eq!(all_local[2].upstream_number, Some(14));
}

#[test]
fn promote_local_pr_dry_run_previews_plan_without_push_or_gh_call() {
    let work_tmp = tempfile::tempdir().expect("work tempdir");
    let bare_tmp = tempfile::tempdir().expect("bare tempdir");
    let (repo, _pr) =
        setup_repo_with_bare_remote_and_five_commit_pr(work_tmp.path(), bare_tmp.path());

    let bridge = MockGhBridge::new(vec![]);
    let mut opts = PromoteOptions::new(7);
    opts.dry_run = true;
    opts.verification = Some(VerificationSummary {
        passed: true,
        checks: vec![
            "cargo clippy --workspace --all-targets -- -D warnings".to_string(),
            "cargo test --workspace --all-targets".to_string(),
        ],
        notes: Some("Zero warnings".to_string()),
    });

    let result = promote_local_pr(&repo, &bridge, opts).expect("dry-run promote");
    assert!(!result.pushed);
    assert!(result.upstream_pr.is_none());
    assert!(result.plan.dry_run);
    assert!(result.plan.squashed_commit_oid.is_none());
    assert_eq!(result.plan.original_commit_count, 5);
    assert_eq!(result.plan.promotion_branch, "promote/pr-7");
    assert_eq!(result.plan.upstream_issue_number, Some(13));
    assert!(result.plan.body.contains("Closes #13"));
    assert!(result.plan.body.contains("## Local Review Summary"));
    assert!(
        result
            .plan
            .body
            .contains("2 total (1 approved, 1 changes requested, 0 commented)")
    );
    assert!(result.plan.body.contains("## Verification Status"));
    assert!(result.plan.body.contains("PASSED"));

    // No gh pr create call was made.
    assert!(bridge.recorded_prs().is_empty());

    // Neither local repo nor bare remote received the promotion branch.
    assert!(repo.rev_parse_opt("refs/heads/promote/pr-7").is_none());
    let bare_refs = run_git(bare_tmp.path(), &["for-each-ref", "--format=%(refname)"]);
    assert!(
        !bare_refs.contains("promote/pr-7"),
        "dry-run must not push to remote, got refs: {bare_refs}"
    );

    let preview = format_promotion_plan_preview(&result.plan);
    assert!(preview.contains("[dry-run] Promotion Plan for local PR #7"));
    assert!(preview.contains("5 commits"));
}

#[test]
fn promote_local_pr_squashes_five_commits_into_one_clean_commit_on_bare_remote() {
    let work_tmp = tempfile::tempdir().expect("work tempdir");
    let bare_tmp = tempfile::tempdir().expect("bare tempdir");
    let (repo, _pr) =
        setup_repo_with_bare_remote_and_five_commit_pr(work_tmp.path(), bare_tmp.path());

    let main_oid_before = repo.rev_parse_opt("refs/heads/main").expect("main before");
    let trial_oid_before = repo
        .rev_parse_opt("refs/heads/trial/issue-13")
        .expect("trial before");

    let bridge = MockGhBridge::new(vec![]);
    let mut opts = PromoteOptions::new(7);
    opts.verification = Some(VerificationSummary {
        passed: true,
        checks: vec!["cargo test --workspace --all-targets".to_string()],
        notes: None,
    });

    let result = promote_local_pr(&repo, &bridge, opts).expect("promote_local_pr");
    assert!(result.pushed);
    assert_eq!(result.plan.original_commit_count, 5);
    assert!(result.plan.squashed_commit_oid.is_some());

    let upstream_pr = result.upstream_pr.expect("upstream_pr created");
    assert_eq!(upstream_pr.number, Some(100));
    assert_eq!(
        upstream_pr.url,
        "https://github.com/deshihito/AgentGithub/pull/100"
    );

    // Verify bare remote has exactly 1 squashed commit on `promote/pr-7` ahead of `main`.
    let remote_commit_count = run_git(
        bare_tmp.path(),
        &[
            "rev-list",
            "--count",
            "refs/heads/main..refs/heads/promote/pr-7",
        ],
    );
    assert_eq!(
        remote_commit_count, "1",
        "remote promotion branch must contain exactly 1 squashed commit"
    );

    // Verify final file contents on the remote squashed commit match the 5th trial commit.
    let remote_src_a = run_git(
        bare_tmp.path(),
        &["cat-file", "-p", "refs/heads/promote/pr-7:src_a.txt"],
    );
    let remote_src_b = run_git(
        bare_tmp.path(),
        &["cat-file", "-p", "refs/heads/promote/pr-7:src_b.txt"],
    );
    assert_eq!(remote_src_a, "final clean implementation");
    assert_eq!(remote_src_b, "clean helper v2");

    // Verify local `main` was not polluted and local trial branch keeps all 5 commits.
    assert_eq!(repo.rev_parse_opt("refs/heads/main"), Some(main_oid_before));
    assert_eq!(
        repo.rev_parse_opt("refs/heads/trial/issue-13"),
        Some(trial_oid_before)
    );
    let local_trial_count = repo
        .run(&[
            "rev-list",
            "--count",
            "refs/heads/main..refs/heads/trial/issue-13",
        ])
        .expect("trial count");
    assert_eq!(local_trial_count.trim(), "5");

    // Verify MockGhBridge received the clean title, head/base, and structured body.
    let recorded = bridge.recorded_prs();
    assert_eq!(recorded.len(), 1);
    let req = &recorded[0];
    assert_eq!(req.base_branch, "main");
    assert_eq!(req.head_branch, "promote/pr-7");
    assert_eq!(req.title, "feat(cli): add upstream GitHub promotion bridge");
    assert_eq!(req.labels, vec!["enhancement".to_string()]);
    assert!(req.body.contains("Closes #13"));
    assert!(
        req.body
            .contains("Squashed 5 local trial commit(s) into 1 clean commit")
    );
    assert!(
        req.body
            .contains("Round 1 (`agent-reviewer` — CHANGES_REQUESTED)")
    );
    assert!(req.body.contains("Round 2 (`agent-reviewer` — APPROVED)"));
    assert!(req.body.contains("- **Result**: PASSED"));
    assert!(req.body.contains("`src_a.txt`"));
    assert!(req.body.contains("`src_b.txt`"));
}

#[test]
fn promote_local_pr_rejects_overwriting_base_or_trial_branch() {
    let work_tmp = tempfile::tempdir().expect("work tempdir");
    let bare_tmp = tempfile::tempdir().expect("bare tempdir");
    let (repo, _pr) =
        setup_repo_with_bare_remote_and_five_commit_pr(work_tmp.path(), bare_tmp.path());

    let bridge = MockGhBridge::new(vec![]);

    let mut same_as_main = PromoteOptions::new(7);
    same_as_main.promotion_branch = Some("main".to_string());
    assert!(promote_local_pr(&repo, &bridge, same_as_main).is_err());

    let mut same_as_trial = PromoteOptions::new(7);
    same_as_trial.promotion_branch = Some("trial/issue-13".to_string());
    assert!(promote_local_pr(&repo, &bridge, same_as_trial).is_err());

    assert!(bridge.recorded_prs().is_empty());
}

#[test]
fn parse_pr_number_from_url_handles_valid_and_invalid_urls() {
    assert_eq!(
        parse_pr_number_from_url("https://github.com/deshihito/AgentGithub/pull/42"),
        Some(42)
    );
    assert_eq!(
        parse_pr_number_from_url("https://github.com/deshihito/AgentGithub/pull/99/\n"),
        Some(99)
    );
    assert_eq!(
        parse_pr_number_from_url("https://github.com/deshihito/AgentGithub/issues/13"),
        None
    );
}
