#[path = "../src/cmd_pr.rs"]
mod cmd_pr;

use agh_core::git_exec::{GitRepo, init_test_repo};
use agh_core::types::{PrState, PullRequest, ReviewDecision};
use agh_intent::worktree::WorktreeManager;
use clap::Parser;
use cmd_pr::{PrCli, execute};

fn run_pr(repo: &GitRepo, args: &[&str]) -> String {
    let mut argv = vec!["pr"];
    argv.extend_from_slice(args);
    let cli = PrCli::try_parse_from(argv).expect("parse pr cli args");
    execute(repo, &cli.command).expect("execute pr command")
}

fn commit_file_in_worktree(wt_path: &std::path::Path, rel_path: &str, content: &str, msg: &str) {
    let wt_repo = GitRepo::discover(wt_path).expect("discover worktree repo");
    std::fs::write(wt_path.join(rel_path), content).expect("write file in worktree");
    wt_repo.run(&["add", rel_path]).expect("git add");
    wt_repo.run(&["commit", "-m", msg]).expect("git commit");
}

#[test]
fn concurrent_worktrees_pr_lifecycle_inline_reviews_and_squash_merge() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let wt_mgr = WorktreeManager::new(repo.clone());

    // 1. Spawn 2 independent worktrees concurrently (separate threads).
    let mgr_a = wt_mgr.clone();
    let mgr_b = wt_mgr.clone();
    let handle_a = std::thread::spawn(move || mgr_a.spawn_worktree("feat/alpha", "main"));
    let handle_b = std::thread::spawn(move || mgr_b.spawn_worktree("feat/beta", "main"));

    let wt_a = handle_a
        .join()
        .expect("thread a join")
        .expect("spawn feat/alpha");
    let wt_b = handle_b
        .join()
        .expect("thread b join")
        .expect("spawn feat/beta");

    assert!(wt_a.path.exists());
    assert!(wt_b.path.exists());
    assert_ne!(wt_a.path, wt_b.path);

    let active = wt_mgr.list_worktrees().expect("list_worktrees");
    assert_eq!(active.len(), 2);
    assert_eq!(
        active.iter().map(|w| w.branch.as_str()).collect::<Vec<_>>(),
        vec!["feat/alpha", "feat/beta"]
    );

    // 2. Make distinct multi-commit changes in each isolated worktree.
    commit_file_in_worktree(
        &wt_a.path,
        "alpha.txt",
        "alpha line 1\nalpha line 2\n",
        "feat(alpha): initial file",
    );
    commit_file_in_worktree(
        &wt_a.path,
        "alpha.txt",
        "alpha line 1\nalpha line 2\nalpha line 3\n",
        "feat(alpha): extend file",
    );

    commit_file_in_worktree(
        &wt_b.path,
        "beta.txt",
        "beta line 1\nbeta line 2\n",
        "feat(beta): initial file",
    );
    commit_file_in_worktree(
        &wt_b.path,
        "beta.txt",
        "beta line 1\nbeta line 2\nbeta line 3\n",
        "feat(beta): extend file",
    );

    // 3. Create 2 PRs via gh-compatible CLI args.
    let create_1 = run_pr(
        &repo,
        &[
            "create",
            "--base",
            "main",
            "--head",
            "feat/alpha",
            "--title",
            "Add alpha module",
            "--body",
            "Implements alpha in isolated worktree",
            "--issue",
            "101",
        ],
    );
    assert!(create_1.contains("Created PR #1"));

    let create_2 = run_pr(
        &repo,
        &[
            "create",
            "--base",
            "main",
            "--head",
            "feat/beta",
            "--title",
            "Add beta module",
            "--body",
            "Implements beta in isolated worktree",
            "--issue",
            "102",
        ],
    );
    assert!(create_2.contains("Created PR #2"));

    // 4. Verify `pr list --state open --json` and `pr diff`.
    let list_json = run_pr(&repo, &["list", "--state", "open", "--json"]);
    let open_prs: Vec<PullRequest> = serde_json::from_str(&list_json).expect("parse list json");
    assert_eq!(open_prs.len(), 2);
    assert_eq!(open_prs[0].linked_issue, Some(101));
    assert_eq!(open_prs[1].linked_issue, Some(102));
    assert!(open_prs[0].worktree_path.is_some());
    assert!(open_prs[1].worktree_path.is_some());

    let diff_1 = run_pr(&repo, &["diff", "1"]);
    assert!(diff_1.contains("alpha.txt"));
    assert!(diff_1.contains("+alpha line 3"));

    let diff_2 = run_pr(&repo, &["diff", "2"]);
    assert!(diff_2.contains("beta.txt"));
    assert!(diff_2.contains("+beta line 3"));

    // 5. Post inline file:line review comments and approvals on both PRs.
    run_pr(
        &repo,
        &[
            "review",
            "1",
            "--comment",
            "--body",
            "Nice structure on line 2",
            "--path",
            "alpha.txt",
            "--line",
            "2",
        ],
    );
    run_pr(&repo, &["review", "1", "--approve", "--body", "LGTM"]);

    run_pr(
        &repo,
        &[
            "review",
            "2",
            "--request-changes",
            "--body",
            "Check line 1 naming",
            "--path",
            "beta.txt",
            "--line",
            "1",
        ],
    );
    run_pr(&repo, &["review", "2", "--approve", "--body", "Approved"]);

    let pr1_view_json = run_pr(&repo, &["view", "1", "--json"]);
    let pr1: PullRequest = serde_json::from_str(&pr1_view_json).expect("parse pr1 json");
    assert_eq!(pr1.reviews.len(), 2);
    assert_eq!(pr1.reviews[0].decision, ReviewDecision::Commented);
    assert_eq!(pr1.reviews[0].inline_comments.len(), 1);
    assert_eq!(
        pr1.reviews[0].inline_comments[0].path.as_deref(),
        Some("alpha.txt")
    );
    assert_eq!(pr1.reviews[0].inline_comments[0].line, Some(2));
    assert_eq!(pr1.reviews[1].decision, ReviewDecision::Approved);

    let pr2_view_json = run_pr(&repo, &["view", "2", "--json"]);
    let pr2: PullRequest = serde_json::from_str(&pr2_view_json).expect("parse pr2 json");
    assert_eq!(pr2.reviews.len(), 2);
    assert_eq!(pr2.reviews[0].decision, ReviewDecision::ChangesRequested);
    assert_eq!(
        pr2.reviews[0].inline_comments[0].path.as_deref(),
        Some("beta.txt")
    );
    assert_eq!(pr2.reviews[0].inline_comments[0].line, Some(1));

    // 6. Squash-merge both PRs into `main` with `--delete-branch`.
    let merge_1 = run_pr(&repo, &["merge", "1", "--squash", "--delete-branch"]);
    assert!(merge_1.contains("Merged PR #1 into main via squash"));

    let merge_2 = run_pr(&repo, &["merge", "2", "--squash", "--delete-branch"]);
    assert!(merge_2.contains("Merged PR #2 into main via squash"));

    // 7. Verify both files landed on `main`, history was squashed, and worktrees/branches are gone.
    assert_eq!(
        std::fs::read_to_string(repo.root().join("alpha.txt")).expect("read alpha.txt"),
        "alpha line 1\nalpha line 2\nalpha line 3\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.root().join("beta.txt")).expect("read beta.txt"),
        "beta line 1\nbeta line 2\nbeta line 3\n"
    );

    let main_log = repo.run(&["log", "--oneline", "main"]).expect("git log");
    assert_eq!(
        main_log.lines().count(),
        3,
        "expected initial commit + 2 squash commits, got:\n{main_log}"
    );

    assert!(wt_mgr.list_worktrees().expect("list_worktrees").is_empty());
    assert!(!wt_a.path.exists());
    assert!(!wt_b.path.exists());
    assert!(repo.rev_parse_opt("refs/heads/feat/alpha").is_none());
    assert!(repo.rev_parse_opt("refs/heads/feat/beta").is_none());

    let merged_json = run_pr(&repo, &["list", "--state", "merged", "--json"]);
    let merged_prs: Vec<PullRequest> =
        serde_json::from_str(&merged_json).expect("parse merged json");
    assert_eq!(merged_prs.len(), 2);
    assert!(merged_prs.iter().all(|p| p.state == PrState::Merged));
    assert!(merged_prs.iter().all(|p| p.worktree_path.is_none()));
}

#[test]
fn pr_create_auto_spawns_worktree_and_close_cleans_up() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let wt_mgr = WorktreeManager::new(repo.clone());

    run_pr(
        &repo,
        &[
            "create",
            "--base",
            "main",
            "--head",
            "feat/auto-spawn",
            "--title",
            "Auto worktree PR",
            "--body",
            "Spawns worktree automatically",
        ],
    );

    let active = wt_mgr.list_worktrees().expect("list_worktrees");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].branch, "feat/auto-spawn");
    let spawned_path = active[0].path.clone();
    assert!(spawned_path.exists());

    let close_out = run_pr(&repo, &["close", "1", "--delete-branch"]);
    assert!(close_out.contains("Closed PR #1"));

    assert!(wt_mgr.list_worktrees().expect("list_worktrees").is_empty());
    assert!(!spawned_path.exists());
    assert!(repo.rev_parse_opt("refs/heads/feat/auto-spawn").is_none());

    let view_json = run_pr(&repo, &["view", "1", "--json"]);
    let pr: PullRequest = serde_json::from_str(&view_json).expect("parse closed pr");
    assert_eq!(pr.state, PrState::Closed);
    assert!(pr.worktree_path.is_none());
}
