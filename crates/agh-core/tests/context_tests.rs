use agh_core::context::{ContextResolution, ContextStore, sanitize_branch};
use agh_core::git_exec::init_test_repo;

#[test]
fn test_three_tier_checkpoints_retrieval_and_atomic_rewind() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let store = ContextStore::new(repo.clone());
    let branch = "main";

    // Commit 1 + Checkpoint 1
    let file_path = repo.root().join("src_state.txt");
    std::fs::write(&file_path, "v1: initial parser skeleton\n").expect("write v1");
    repo.run(&["add", "src_state.txt"]).expect("git add v1");
    repo.run(&["commit", "-m", "feat: v1 parser skeleton"])
        .expect("git commit v1");
    let head_v1 = repo.rev_parse_opt("HEAD").expect("head v1");

    let cp1_id = store
        .checkpoint(
            branch,
            "Goal: build deterministic parser",
            "Milestone 1: landed initial parser skeleton and tokenizer types.",
            "OTA-1: read spec -> drafted Token enum -> ran unit check -> green.",
            Some(101),
        )
        .expect("checkpoint 1");
    assert!(cp1_id.starts_with("cp-"));

    // Commit 2 + Checkpoint 2
    std::fs::write(&file_path, "v2: recursive descent expressions\n").expect("write v2");
    repo.run(&["add", "src_state.txt"]).expect("git add v2");
    repo.run(&["commit", "-m", "feat: v2 expressions"])
        .expect("git commit v2");
    let head_v2 = repo.rev_parse_opt("HEAD").expect("head v2");

    let cp2_id = store
        .checkpoint(
            branch,
            "Goal: build deterministic parser",
            "Milestone 2: added recursive descent expressions and precedence table.",
            "OTA-2: observed left-recursion ambiguity -> switched to Pratt parsing -> verified 12 cases.",
            Some(102),
        )
        .expect("checkpoint 2");
    assert_ne!(cp1_id, cp2_id);

    // Commit 3 + Checkpoint 3 (with clear Roadmap < Summary < Trace byte lengths)
    std::fs::write(&file_path, "v3: experimental speculative optimization\n").expect("write v3");
    repo.run(&["add", "src_state.txt"]).expect("git add v3");
    repo.run(&["commit", "-m", "feat: v3 speculative optimization"])
        .expect("git commit v3");
    let head_v3 = repo.rev_parse_opt("HEAD").expect("head v3");
    assert_ne!(head_v1, head_v2);
    assert_ne!(head_v2, head_v3);

    let roadmap_v3 = "Goal: build deterministic parser";
    let summary_v3 = "Milestone 3: attempted speculative optimization; rejected naive memoization due to memory blowup.";
    let trace_v3 = "OTA-3 Step 1: profiled hot loop on 50k LOC fixture. \
                    Step 2: tried unbounded AST memo table -> RSS spiked to 1.8GB. \
                    Step 3: rejected unbounded cache hypothesis and noted bounded arena candidate for next session.";

    let cp3_id = store
        .checkpoint(branch, roadmap_v3, summary_v3, trace_v3, Some(103))
        .expect("checkpoint 3");
    assert_ne!(cp2_id, cp3_id);

    // Verify list_checkpoints walks all 3 checkpoints newest-first
    let history = store.list_checkpoints(branch).expect("list_checkpoints");
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].id, cp3_id);
    assert_eq!(history[0].commit_oid, head_v3);
    assert_eq!(history[1].id, cp2_id);
    assert_eq!(history[1].commit_oid, head_v2);
    assert_eq!(history[2].id, cp1_id);
    assert_eq!(history[2].commit_oid, head_v1);

    // Verify strictly scoped 3-tier retrieval: Roadmap < Summary < Trace
    let r_roadmap = store
        .retrieve(branch, ContextResolution::Roadmap)
        .expect("retrieve roadmap");
    let r_summary = store
        .retrieve(branch, ContextResolution::Summary)
        .expect("retrieve summary");
    let r_trace = store
        .retrieve(branch, ContextResolution::Trace)
        .expect("retrieve trace");

    assert_eq!(r_roadmap.checkpoint_id, cp3_id);
    assert_eq!(r_roadmap.content, roadmap_v3);
    assert_eq!(r_summary.content, summary_v3);
    assert_eq!(r_trace.content, trace_v3);
    assert_eq!(r_trace.pr_snapshot, Some(103));

    assert!(
        r_roadmap.content.len() < r_summary.content.len(),
        "Roadmap ({}) must be strictly smaller than Summary ({})",
        r_roadmap.content.len(),
        r_summary.content.len()
    );
    assert!(
        r_summary.content.len() < r_trace.content.len(),
        "Summary ({}) must be strictly smaller than Trace ({})",
        r_summary.content.len(),
        r_trace.content.len()
    );
    assert!(!r_roadmap.content.contains("OTA-3"));
    assert!(!r_summary.content.contains("OTA-3"));

    // Atomic rewind back to checkpoint 1
    let outcome = store.rewind(branch, &cp1_id).expect("rewind to cp1");
    assert_eq!(outcome.checkpoint.id, cp1_id);
    assert_eq!(outcome.pr_snapshot, Some(101));
    assert_eq!(outcome.restored_head_oid, head_v1);

    // Working tree file content and HEAD must be restored to v1
    let restored_file = std::fs::read_to_string(&file_path).expect("read restored file");
    assert_eq!(restored_file, "v1: initial parser skeleton\n");
    assert_eq!(
        repo.rev_parse_opt("HEAD").as_deref(),
        Some(head_v1.as_str())
    );

    // Context ref tip and history must be rewound cleanly to checkpoint 1
    let rewound_history = store
        .list_checkpoints(branch)
        .expect("list_checkpoints after rewind");
    assert_eq!(rewound_history.len(), 1);
    assert_eq!(rewound_history[0].id, cp1_id);

    let rewound_summary = store
        .retrieve(branch, ContextResolution::Summary)
        .expect("retrieve after rewind");
    assert_eq!(rewound_summary.checkpoint_id, cp1_id);
    assert_eq!(
        rewound_summary.content,
        "Milestone 1: landed initial parser skeleton and tokenizer types."
    );
    assert_eq!(rewound_summary.pr_snapshot, Some(101));

    // Working tree must remain completely clean after rewind
    let status = repo.run(&["status", "--porcelain"]).expect("git status");
    assert!(
        status.trim().is_empty(),
        "working tree must be clean after rewind, got: {status}"
    );
}

#[test]
fn test_branch_sanitization_and_missing_checkpoint_errors() {
    assert_eq!(
        sanitize_branch("feat/phase-4-1-context").expect("sanitize"),
        "feat__phase-4-1-context"
    );
    assert_eq!(
        ContextStore::ref_name("feat/phase-4-1-context").expect("ref_name"),
        "refs/agh/context/feat__phase-4-1-context"
    );
    assert!(sanitize_branch("   ").is_err());

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let store = ContextStore::new(repo);

    // Empty branch returns empty history and NotFound on retrieve/rewind
    assert!(
        store
            .list_checkpoints("feat/nonexistent")
            .expect("empty list")
            .is_empty()
    );
    assert!(
        store
            .retrieve("feat/nonexistent", ContextResolution::Roadmap)
            .is_err()
    );
    assert!(store.rewind("feat/nonexistent", "cp-00000000").is_err());

    // Checkpoint on slashed branch works and unknown checkpoint_id errors cleanly
    let cp_id = store
        .checkpoint("feat/phase-4-1-context", "R", "S", "T", None)
        .expect("checkpoint slashed branch");
    assert!(cp_id.starts_with("cp-"));
    assert!(
        store
            .rewind("feat/phase-4-1-context", "cp-deadbeef")
            .is_err()
    );
}
