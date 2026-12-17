use agh_core::git_exec::{GitRepo, init_test_repo};
use agh_core::index::{CACHE_FILENAME, DerivedIndex, ISSUES_REF_PREFIX, PRS_REF_PREFIX};
use agh_core::types::{Issue, IssueState, PrState, PullRequest};
use serde::Serialize;

fn write_entity_ref<T: Serialize>(
    repo: &GitRepo,
    ref_name: &str,
    blob_filename: &str,
    entity: &T,
    parent_oid: Option<&str>,
) -> String {
    let payload = serde_json::to_vec(entity).expect("serialize entity");
    let blob_oid = repo.write_blob(&payload).expect("write_blob");
    let tree_oid = repo
        .write_single_file_tree(blob_filename, &blob_oid)
        .expect("write_single_file_tree");
    let commit_oid = repo
        .commit_tree(&tree_oid, parent_oid, &format!("update {ref_name}\n"))
        .expect("commit_tree");
    repo.update_ref(ref_name, &commit_oid, parent_oid)
        .expect("update_ref");
    commit_oid
}

fn sample_issue(
    number: u64,
    title: &str,
    state: IssueState,
    labels: &[&str],
    assignees: &[&str],
) -> Issue {
    Issue {
        number,
        title: title.to_string(),
        body: format!("Body for issue #{number}"),
        state,
        author: "alice".to_string(),
        labels: labels.iter().map(|s| (*s).to_string()).collect(),
        assignees: assignees.iter().map(|s| (*s).to_string()).collect(),
        comments: Vec::new(),
        upstream_number: None,
        created_at: 1_700_000_000 + number,
        updated_at: 1_700_000_100 + number,
    }
}

fn sample_pr(
    number: u64,
    title: &str,
    state: PrState,
    base_branch: &str,
    head_branch: &str,
) -> PullRequest {
    PullRequest {
        number,
        title: title.to_string(),
        body: format!("Body for PR #{number}"),
        state,
        author: "bob".to_string(),
        base_branch: base_branch.to_string(),
        head_branch: head_branch.to_string(),
        base_oid: Some("1111111111111111111111111111111111111111".to_string()),
        head_oid: Some("2222222222222222222222222222222222222222".to_string()),
        worktree_path: None,
        linked_issue: Some(number),
        labels: vec!["phase-1".to_string()],
        reviews: Vec::new(),
        comments: Vec::new(),
        conflict_peers: Vec::new(),
        created_at: 1_700_001_000 + number,
        updated_at: 1_700_001_100 + number,
    }
}

fn seed_sample_refs(repo: &GitRepo) -> (String, String) {
    let i1 = sample_issue(
        1,
        "Implement redb cache",
        IssueState::Open,
        &["core", "perf"],
        &["agent-a", "alice"],
    );
    let i2 = sample_issue(
        2,
        "Fix git ref parsing",
        IssueState::Closed,
        &["bug", "core"],
        &["agent-b"],
    );
    let i3 = sample_issue(
        3,
        "Add doctor rebuild",
        IssueState::Open,
        &["cli", "perf"],
        &["agent-a"],
    );

    // Mix `state.json` and `event.json` commit blob payloads.
    let i1_oid = write_entity_ref(repo, "refs/agh/issues/1", "state.json", &i1, None);
    write_entity_ref(repo, "refs/agh/issues/2", "event.json", &i2, None);
    write_entity_ref(repo, "refs/agh/issues/3", "state.json", &i3, None);

    let p1 = sample_pr(10, "feat: cache", PrState::Open, "main", "feat/cache");
    let p2 = sample_pr(11, "fix: refs", PrState::Merged, "main", "fix/refs");
    let p3 = sample_pr(12, "wip: release", PrState::Closed, "release", "feat/cache");

    let p1_oid = write_entity_ref(repo, "refs/agh/prs/10", "event.json", &p1, None);
    write_entity_ref(repo, "refs/agh/prs/11", "state.json", &p2, None);
    write_entity_ref(repo, "refs/agh/prs/12", "state.json", &p3, None);

    (i1_oid, p1_oid)
}

#[test]
fn incremental_sync_watermark_hits_and_filtered_queries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let (i1_oid, p1_oid) = seed_sample_refs(&repo);

    let index = DerivedIndex::open(&repo).expect("open DerivedIndex");
    assert_eq!(index.path(), repo.agh_dir().join(CACHE_FILENAME));
    assert!(index.path().exists());

    // First sync populates all 3 issues and 3 PRs.
    let first = index.sync_incremental(&repo).expect("first sync");
    assert_eq!(first.issues_updated, 3);
    assert_eq!(first.prs_updated, 3);
    assert_eq!(first.refs_skipped, 0);
    assert_eq!(first.refs_pruned, 0);
    assert_eq!(first.total_reloaded(), 6);

    assert_eq!(
        index
            .get_watermark("refs/agh/issues/1")
            .expect("watermark")
            .as_deref(),
        Some(i1_oid.as_str())
    );
    assert_eq!(
        index
            .get_watermark("refs/agh/prs/10")
            .expect("watermark")
            .as_deref(),
        Some(p1_oid.as_str())
    );

    // Second sync with unchanged refs must hit all watermarks (0 reloads).
    let second = index.sync_incremental(&repo).expect("second sync");
    assert_eq!(second.issues_updated, 0);
    assert_eq!(second.prs_updated, 0);
    assert_eq!(second.total_reloaded(), 0);
    assert_eq!(second.refs_skipped, 6);
    assert_eq!(second.refs_pruned, 0);

    // Verify filtered issue queries.
    let all_issues = index.query_issues(None, None, None).expect("all issues");
    assert_eq!(
        all_issues.iter().map(|i| i.number).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    let open_perf_agent_a = index
        .query_issues(Some(IssueState::Open), Some("perf"), Some("agent-a"))
        .expect("filtered issues");
    assert_eq!(
        open_perf_agent_a
            .iter()
            .map(|i| i.number)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );

    let closed_core = index
        .query_issues(Some(IssueState::Closed), Some("core"), None)
        .expect("closed core issues");
    assert_eq!(
        closed_core.iter().map(|i| i.number).collect::<Vec<_>>(),
        vec![2]
    );

    let no_match = index
        .query_issues(Some(IssueState::Closed), Some("perf"), None)
        .expect("no match issues");
    assert!(no_match.is_empty());

    // Verify filtered PR queries.
    let all_prs = index.query_prs(None, None, None).expect("all prs");
    assert_eq!(
        all_prs.iter().map(|p| p.number).collect::<Vec<_>>(),
        vec![10, 11, 12]
    );

    let open_main_prs = index
        .query_prs(Some(PrState::Open), Some("main"), None)
        .expect("open main prs");
    assert_eq!(
        open_main_prs.iter().map(|p| p.number).collect::<Vec<_>>(),
        vec![10]
    );

    let feat_cache_prs = index
        .query_prs(None, None, Some("feat/cache"))
        .expect("head branch prs");
    assert_eq!(
        feat_cache_prs.iter().map(|p| p.number).collect::<Vec<_>>(),
        vec![10, 12]
    );

    let merged_fix = index
        .query_prs(Some(PrState::Merged), Some("main"), Some("fix/refs"))
        .expect("merged fix pr");
    assert_eq!(merged_fix.len(), 1);
    assert_eq!(merged_fix[0].number, 11);

    // Update 1 issue ref, add 1 PR ref, and delete 1 issue ref; verify partial reload + prune.
    let mut updated_i1 = index.get_issue(1).expect("get issue 1").expect("exists");
    updated_i1.state = IssueState::Closed;
    updated_i1.labels.push("done".to_string());
    write_entity_ref(
        &repo,
        &format!("{ISSUES_REF_PREFIX}1"),
        "state.json",
        &updated_i1,
        Some(&i1_oid),
    );

    let p4 = sample_pr(13, "feat: extra", PrState::Open, "main", "feat/extra");
    write_entity_ref(
        &repo,
        &format!("{PRS_REF_PREFIX}13"),
        "state.json",
        &p4,
        None,
    );

    repo.run(&["update-ref", "-d", "refs/agh/issues/2"])
        .expect("delete ref");

    let third = index.sync_incremental(&repo).expect("third sync");
    assert_eq!(third.issues_updated, 1);
    assert_eq!(third.prs_updated, 1);
    assert_eq!(third.refs_skipped, 4);
    assert_eq!(third.refs_pruned, 1);

    assert!(index.get_issue(2).expect("get deleted issue").is_none());
    assert!(
        index
            .get_watermark("refs/agh/issues/2")
            .expect("deleted watermark")
            .is_none()
    );
    assert_eq!(
        index
            .get_issue(1)
            .expect("get updated issue")
            .expect("exists")
            .state,
        IssueState::Closed
    );
    assert!(index.get_pr(13).expect("get new pr").is_some());
}

#[test]
fn delete_cache_and_rebuild_produces_byte_identical_outputs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    seed_sample_refs(&repo);

    let snapshot_json = |idx: &DerivedIndex| -> Vec<u8> {
        let issues_all = idx.query_issues(None, None, None).expect("issues_all");
        let issues_open = idx
            .query_issues(Some(IssueState::Open), None, Some("agent-a"))
            .expect("issues_open");
        let prs_all = idx.query_prs(None, None, None).expect("prs_all");
        let prs_main = idx.query_prs(None, Some("main"), None).expect("prs_main");
        let watermarks = idx.all_watermarks().expect("watermarks");

        serde_json::to_vec(&(issues_all, issues_open, prs_all, prs_main, watermarks))
            .expect("serialize snapshot")
    };

    let cache_path = repo.agh_dir().join(CACHE_FILENAME);

    let baseline_bytes = {
        let index = DerivedIndex::open(&repo).expect("open baseline");
        let stats = index.sync_incremental(&repo).expect("baseline sync");
        assert_eq!(stats.total_reloaded(), 6);
        snapshot_json(&index)
    };

    // Manually delete `.git/agh/cache.redb` and verify automatic recovery via `sync_incremental`.
    assert!(cache_path.exists());
    std::fs::remove_file(&cache_path).expect("remove cache.redb");
    assert!(!cache_path.exists());

    let recovered_index = DerivedIndex::open(&repo).expect("reopen after delete");
    let sync_stats = recovered_index
        .sync_incremental(&repo)
        .expect("sync after delete");
    assert_eq!(sync_stats.total_reloaded(), 6);
    assert_eq!(sync_stats.refs_skipped, 0);

    let after_delete_sync_bytes = snapshot_json(&recovered_index);
    assert_eq!(
        baseline_bytes, after_delete_sync_bytes,
        "query outputs after deleting cache.redb and syncing must be byte-for-byte identical"
    );

    // Run full deterministic `rebuild` (`agh doctor --rebuild-index`) and verify byte-identical output.
    let rebuild_stats = recovered_index.rebuild(&repo).expect("rebuild");
    assert_eq!(rebuild_stats.issues_updated, 3);
    assert_eq!(rebuild_stats.prs_updated, 3);
    assert_eq!(rebuild_stats.refs_skipped, 0);

    let after_rebuild_bytes = snapshot_json(&recovered_index);
    assert_eq!(
        baseline_bytes, after_rebuild_bytes,
        "query outputs after full rebuild must be byte-for-byte identical"
    );
}
