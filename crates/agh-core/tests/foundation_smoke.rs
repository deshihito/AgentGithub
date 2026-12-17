use agh_core::git_exec::init_test_repo;
use agh_core::types::{IssueState, LineRange};

#[test]
fn foundation_git_plumbing_roundtrip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");

    let blob_oid = repo.write_blob(b"{\"hello\":\"agh\"}").expect("write_blob");
    let tree_oid = repo
        .write_single_file_tree("event.json", &blob_oid)
        .expect("write_tree");
    let commit_oid = repo
        .commit_tree(&tree_oid, None, "init event\n\nAgh-Event: test\n")
        .expect("commit_tree");
    repo.update_ref("refs/agh/test/1", &commit_oid, None)
        .expect("update_ref");

    let refs = repo.list_refs("refs/agh/test/").expect("list_refs");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].0, "refs/agh/test/1");
    assert_eq!(refs[0].1, commit_oid);

    let payload = repo
        .cat_file("refs/agh/test/1:event.json")
        .expect("cat_file");
    assert_eq!(payload, b"{\"hello\":\"agh\"}");

    // Ensure git log on main is completely clean
    let log = repo.run(&["log", "--oneline"]).expect("git log");
    assert_eq!(log.lines().count(), 1);
}

#[test]
fn foundation_types_sanity() {
    assert_eq!(IssueState::Open, IssueState::Open);
    let r1 = LineRange { start: 10, end: 20 };
    let r2 = LineRange { start: 20, end: 30 };
    let r3 = LineRange { start: 21, end: 30 };
    assert!(r1.overlaps(&r2));
    assert!(!r1.overlaps(&r3));
}
