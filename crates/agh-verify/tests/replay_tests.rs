use agh_core::GitRepo;
use agh_core::git_exec::init_test_repo;
use agh_verify::replay::MergeReplayEngine;
use std::fs;

fn commit_file(repo: &GitRepo, path: &str, content: &str, msg: &str) {
    let full = repo.root().join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&full, content).expect("write file");
    repo.run(&["add", path]).expect("git add");
    repo.run(&["commit", "-m", msg]).expect("git commit");
}

fn delete_file(repo: &GitRepo, path: &str, msg: &str) {
    repo.run(&["rm", path]).expect("git rm");
    repo.run(&["commit", "-m", msg]).expect("git commit");
}

#[test]
fn clean_pairwise_merge() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    repo.run(&["checkout", "-b", "pr-a"])
        .expect("checkout pr-a");
    commit_file(&repo, "alpha.txt", "alpha v1\n", "add alpha");

    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "pr-b"])
        .expect("checkout pr-b");
    commit_file(&repo, "beta.txt", "beta v1\n", "add beta");

    repo.run(&["checkout", "main"]).expect("checkout main");

    let report = MergeReplayEngine::replay_pair(&repo, "pr-a", "pr-b").expect("replay_pair");
    assert!(report.clean);
    assert!(report.merged_tree_oid.is_some());
    assert!(report.conflicted_files.is_empty());
    assert!(report.structural_conflicts.is_empty());
    assert!(!report.authored_files_overlap);
    assert!(!report.zero_overlap_lineage_conflict);
    assert_eq!(report.authored_files_a, vec!["alpha.txt"]);
    assert_eq!(report.authored_files_b, vec!["beta.txt"]);
    assert!(
        repo.run(&["status", "--porcelain"])
            .unwrap()
            .trim()
            .is_empty()
    );
}

#[test]
fn overlapping_textual_conflict() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    commit_file(&repo, "shared.txt", "line1\n", "base shared");

    repo.run(&["checkout", "-b", "pr-a"])
        .expect("checkout pr-a");
    commit_file(&repo, "shared.txt", "line1 from A\n", "edit shared A");

    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "pr-b"])
        .expect("checkout pr-b");
    commit_file(&repo, "shared.txt", "line1 from B\n", "edit shared B");

    repo.run(&["checkout", "main"]).expect("checkout main");

    let report = MergeReplayEngine::replay_pair(&repo, "pr-a", "pr-b").expect("replay_pair");
    assert!(!report.clean);
    assert!(report.merged_tree_oid.is_some());
    assert_eq!(report.conflicted_files, vec!["shared.txt"]);
    assert!(report.structural_conflicts.is_empty());
    assert!(report.authored_files_overlap);
    assert!(!report.zero_overlap_lineage_conflict);
}

#[test]
fn structural_modify_delete_conflict() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    commit_file(&repo, "target.txt", "original\n", "base target");

    repo.run(&["checkout", "-b", "pr-mod"])
        .expect("checkout pr-mod");
    commit_file(&repo, "target.txt", "modified\n", "modify target");

    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "pr-del"])
        .expect("checkout pr-del");
    delete_file(&repo, "target.txt", "delete target");

    repo.run(&["checkout", "main"]).expect("checkout main");

    let report = MergeReplayEngine::replay_pair(&repo, "pr-mod", "pr-del").expect("replay_pair");
    assert!(!report.clean);
    assert_eq!(report.conflicted_files, vec!["target.txt"]);
    assert!(
        report
            .structural_conflicts
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("modify/delete")),
        "expected modify/delete structural conflict, got {:?}",
        report.structural_conflicts
    );
    assert!(report.authored_files_overlap);
    assert!(!report.zero_overlap_lineage_conflict);
}

#[test]
fn zero_authored_overlap_lineage_conflict() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    commit_file(&repo, "shared.txt", "v0\n", "c0 shared");
    commit_file(&repo, "a.txt", "a0\n", "c0 a");
    commit_file(&repo, "b.txt", "b0\n", "c0 b");

    // Divergent base A modifies shared.txt, then PR A only modifies a.txt.
    repo.run(&["checkout", "-b", "base-a"])
        .expect("checkout base-a");
    commit_file(&repo, "shared.txt", "v1-from-base-a\n", "base-a shared");
    repo.run(&["checkout", "-b", "pr-a"])
        .expect("checkout pr-a");
    commit_file(&repo, "a.txt", "a1-from-pr-a\n", "pr-a only touches a.txt");

    // Divergent base B (from main) modifies shared.txt differently, then PR B only modifies b.txt.
    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "base-b"])
        .expect("checkout base-b");
    commit_file(&repo, "shared.txt", "v2-from-base-b\n", "base-b shared");
    repo.run(&["checkout", "-b", "pr-b"])
        .expect("checkout pr-b");
    commit_file(&repo, "b.txt", "b1-from-pr-b\n", "pr-b only touches b.txt");

    repo.run(&["checkout", "main"]).expect("checkout main");

    let report = MergeReplayEngine::replay_pair(&repo, "pr-a", "pr-b").expect("replay_pair");
    assert!(
        !report.clean,
        "expected 3-way lineage conflict on shared.txt"
    );
    assert_eq!(report.conflicted_files, vec!["shared.txt"]);
    assert_eq!(report.authored_files_a, vec!["a.txt"]);
    assert_eq!(report.authored_files_b, vec!["b.txt"]);
    assert!(!report.authored_files_overlap);
    assert!(report.zero_overlap_lineage_conflict);
}

#[test]
fn replay_all_active_prs_across_10_branches() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    commit_file(&repo, "contested.txt", "base\n", "seed contested");

    let mut active_prs: Vec<(u64, String)> = Vec::new();

    // PRs 1..=7: disjoint clean files
    for i in 1..=7u64 {
        let branch = format!("pr-{i}");
        repo.run(&["checkout", "main"]).expect("checkout main");
        repo.run(&["checkout", "-b", &branch])
            .expect("checkout branch");
        commit_file(
            &repo,
            &format!("f{i}.txt"),
            &format!("content {i}\n"),
            &format!("add f{i}"),
        );
        active_prs.push((i, branch));
    }

    // PR 8 & PR 9: conflicting textual edits on contested.txt
    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "pr-8"])
        .expect("checkout pr-8");
    commit_file(&repo, "contested.txt", "edit from pr 8\n", "pr 8 edit");
    active_prs.push((8, "pr-8".to_string()));

    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "pr-9"])
        .expect("checkout pr-9");
    commit_file(&repo, "contested.txt", "edit from pr 9\n", "pr 9 edit");
    active_prs.push((9, "pr-9".to_string()));

    // PR 10: structural modify/delete conflict against PR 8 and PR 9
    repo.run(&["checkout", "main"]).expect("checkout main");
    repo.run(&["checkout", "-b", "pr-10"])
        .expect("checkout pr-10");
    delete_file(&repo, "contested.txt", "pr 10 delete contested");
    active_prs.push((10, "pr-10".to_string()));

    repo.run(&["checkout", "main"]).expect("checkout main");
    let head_before = repo.rev_parse_opt("HEAD").expect("HEAD before");

    let batch = MergeReplayEngine::replay_all_active_prs(&repo, "main", &active_prs)
        .expect("replay_all_active_prs");

    // Working tree and HEAD must remain untouched.
    assert_eq!(repo.rev_parse_opt("HEAD").expect("HEAD after"), head_before);
    assert!(
        repo.run(&["status", "--porcelain"])
            .unwrap()
            .trim()
            .is_empty()
    );

    assert_eq!(batch.base_checks.len(), 10);
    assert_eq!(batch.pairwise_checks.len(), 45);
    assert!(batch.base_checks.iter().all(|c| c.report.clean));

    let conflicted_pairs: Vec<(u64, u64)> = batch
        .pairwise_checks
        .iter()
        .filter(|p| !p.report.clean)
        .map(|p| (p.pr_a, p.pr_b))
        .collect();
    assert_eq!(conflicted_pairs, vec![(8, 9), (8, 10), (9, 10)]);
    assert_eq!(batch.total_conflicts, 3);

    // Structural modify/delete conflicts present on (8, 10) and (9, 10).
    for (a, b) in [(8, 10), (9, 10)] {
        let pair = batch
            .pairwise_checks
            .iter()
            .find(|p| p.pr_a == a && p.pr_b == b)
            .expect("pair");
        assert!(
            pair.report
                .structural_conflicts
                .iter()
                .any(|s| s.to_ascii_lowercase().contains("modify/delete")),
            "expected modify/delete on ({a}, {b}), got {:?}",
            pair.report.structural_conflicts
        );
    }
}
