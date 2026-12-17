use agh_core::git_exec::init_test_repo;
use agh_core::types::LineageRecord;
use agh_verify::lineage::{
    CandidateTask, ConflictRiskPredictor, LineageStore, format_execution_plan, plan_execution_queue,
};

fn make_record(
    id: &str,
    files_a: &[&str],
    files_b: &[&str],
    conflicted: bool,
    created_at: u64,
) -> LineageRecord {
    LineageRecord {
        id: id.to_string(),
        base_oid: "0000000000000000000000000000000000000001".to_string(),
        head_a: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        head_b: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        pr_a: 1,
        pr_b: 2,
        authored_files_a: files_a.iter().map(|s| (*s).to_string()).collect(),
        authored_files_b: files_b.iter().map(|s| (*s).to_string()).collect(),
        conflicted,
        conflict_files: Vec::new(),
        structural_conflicts: Vec::new(),
        verify_passed: Some(!conflicted),
        created_at,
    }
}

#[test]
fn lineage_store_persists_reloads_and_exports_valid_jsonl() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let store = LineageStore::new(&repo);

    let mut r1 = make_record(
        "lin-001",
        &["src/router.rs"],
        &["src/router.rs"],
        true,
        1_700_000_010,
    );
    r1.conflict_files = vec!["src/router.rs".to_string()];

    let r2 = make_record(
        "lin-002",
        &["src/docs.rs"],
        &["src/cli.rs"],
        false,
        1_700_000_020,
    );

    let mut r3 = make_record(
        "lin-003",
        &["src/schema.rs"],
        &["src/handler.rs"],
        true,
        1_700_000_030,
    );
    r3.structural_conflicts = vec!["signature mismatch on Handler::execute".to_string()];

    store.record(&r2).expect("record r2");
    store.record(&r1).expect("record r1");
    store.record(&r3).expect("record r3");

    // Verify Git refs exist under `refs/agh/lineage/*` and `main` history is untouched.
    let refs = repo.list_refs("refs/agh/lineage/").expect("list_refs");
    assert_eq!(refs.len(), 3);
    let main_log = repo.run(&["log", "--oneline"]).expect("git log");
    assert_eq!(main_log.lines().count(), 1);

    // Reload individually and via list() (sorted by created_at).
    assert_eq!(store.get("lin-001").expect("get r1"), r1);
    let listed = store.list().expect("list");
    assert_eq!(listed, vec![r1.clone(), r2.clone(), r3.clone()]);

    // Export JSONL and verify every line parses back cleanly.
    let jsonl = store.export_jsonl().expect("export_jsonl");
    let lines: Vec<&str> = jsonl.lines().collect();
    assert_eq!(lines.len(), 3);
    let parsed: Vec<LineageRecord> = lines
        .iter()
        .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
        .collect();
    assert_eq!(parsed, vec![r1, r2, r3]);

    // Invalid IDs are rejected cleanly.
    let bad = make_record("../escape", &["a.rs"], &["b.rs"], false, 1_700_000_040);
    assert!(store.record(&bad).is_err());
    assert!(store.get("missing-id").is_err());
}

#[test]
fn historical_conflicts_raise_risk_and_serialize_colliding_pairs_into_waves() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let store = LineageStore::new(&repo);

    // Record historical conflicts:
    // 1. Same-file hotspot on `src/router.rs` (2/2 conflicts)
    // 2. Cross-file structural co-occurrence conflict between `src/schema.rs` & `src/handler.rs` (2/2 conflicts)
    // 3. Clean independent merges between `docs/guide.md` & `src/metrics.rs`
    let mut h1 = make_record(
        "hist-1",
        &["src/router.rs"],
        &["src/router.rs"],
        true,
        1_700_001_000,
    );
    h1.conflict_files = vec!["src/router.rs".to_string()];

    let mut h2 = make_record(
        "hist-2",
        &["src/router.rs"],
        &["src/router.rs"],
        true,
        1_700_001_100,
    );
    h2.conflict_files = vec!["src/router.rs".to_string()];

    let mut h3 = make_record(
        "hist-3",
        &["src/schema.rs"],
        &["src/handler.rs"],
        true,
        1_700_001_200,
    );
    h3.structural_conflicts = vec!["trait Contract changed".to_string()];

    let mut h4 = make_record(
        "hist-4",
        &["src/schema.rs"],
        &["src/handler.rs"],
        true,
        1_700_001_300,
    );
    h4.structural_conflicts = vec!["field rename broke handler".to_string()];

    let h5 = make_record(
        "hist-5",
        &["docs/guide.md"],
        &["src/metrics.rs"],
        false,
        1_700_001_400,
    );

    for rec in &[h1, h2, h3, h4, h5] {
        store.record(rec).expect("record history");
    }

    let reloaded = store.list().expect("reload history");
    let cold_predictor = ConflictRiskPredictor::from_records(&[]);
    let trained_predictor = ConflictRiskPredictor::from_records(&reloaded);
    assert_eq!(trained_predictor.total_records(), 5);

    let t_router_a = CandidateTask {
        id: "task-router-a".to_string(),
        title: "Add route caching".to_string(),
        target_files: vec!["src/router.rs".to_string()],
        lineage_files: vec![],
        priority: 10,
    };
    let t_router_b = CandidateTask {
        id: "task-router-b".to_string(),
        title: "Refactor route matching".to_string(),
        target_files: vec!["src/router.rs".to_string()],
        lineage_files: vec![],
        priority: 9,
    };
    let t_schema = CandidateTask {
        id: "task-schema".to_string(),
        title: "Extend API schema".to_string(),
        target_files: vec!["src/schema.rs".to_string()],
        lineage_files: vec![],
        priority: 8,
    };
    let t_handler = CandidateTask {
        id: "task-handler".to_string(),
        title: "Update request handler".to_string(),
        target_files: vec!["src/handler.rs".to_string()],
        lineage_files: vec![],
        priority: 7,
    };
    let t_docs = CandidateTask {
        id: "task-docs".to_string(),
        title: "Document CLI flags".to_string(),
        target_files: vec!["docs/guide.md".to_string()],
        lineage_files: vec![],
        priority: 5,
    };
    let t_metrics = CandidateTask {
        id: "task-metrics".to_string(),
        title: "Add latency histogram".to_string(),
        target_files: vec!["src/metrics.rs".to_string()],
        lineage_files: vec![],
        priority: 5,
    };

    // Historical conflicts significantly elevate same-file risk over cold baseline.
    let cold_router_risk = cold_predictor.score_candidate_pair(&t_router_a, &t_router_b);
    let trained_router_risk = trained_predictor.score_candidate_pair(&t_router_a, &t_router_b);
    assert!(
        trained_router_risk.score > cold_router_risk.score,
        "expected trained risk ({}) > cold risk ({})",
        trained_router_risk.score,
        cold_router_risk.score
    );
    assert!((0.0..=1.0).contains(&trained_router_risk.score));
    assert!(trained_router_risk.hotspot_score > 0.9);
    assert!(trained_router_risk.cooccurrence_prior > 0.9);

    // Historical cross-file co-occurrence conflicts elevate disjoint file pair risk above 0.50.
    let cold_cross_risk = cold_predictor.score_candidate_pair(&t_schema, &t_handler);
    let trained_cross_risk = trained_predictor.score_candidate_pair(&t_schema, &t_handler);
    assert_eq!(cold_cross_risk.score, 0.0);
    assert!(
        trained_cross_risk.score >= 0.80,
        "expected high cross-file co-occurrence risk, got {}",
        trained_cross_risk.score
    );

    // Independent pair stays at zero risk.
    let indep_risk = trained_predictor.score_candidate_pair(&t_docs, &t_metrics);
    assert_eq!(indep_risk.score, 0.0);

    // Queue planning separates both colliding pairs across waves while packing independent tasks in Wave 1.
    let candidates = vec![
        t_router_a, t_router_b, t_schema, t_handler, t_docs, t_metrics,
    ];
    let plan = plan_execution_queue(&candidates, &trained_predictor, 0.50);

    assert_eq!(
        plan.waves.len(),
        2,
        "expected 2 waves, got {:?}",
        plan.waves
    );
    let wave_of = |task_id: &str| -> usize {
        plan.waves
            .iter()
            .find(|w| w.task_ids.iter().any(|id| id == task_id))
            .map(|w| w.wave_index)
            .expect("task present in plan")
    };

    // High-risk pairs must be serialized across different waves.
    assert_ne!(wave_of("task-router-a"), wave_of("task-router-b"));
    assert_ne!(wave_of("task-schema"), wave_of("task-handler"));

    // Independent tasks run in parallel in Wave 1.
    assert_eq!(wave_of("task-docs"), 1);
    assert_eq!(wave_of("task-metrics"), 1);

    let rendered = format_execution_plan(&plan);
    assert!(rendered.contains("Execution Plan (2 wave(s)"));
    assert!(rendered.contains("Serialized high-risk pairs:"));
}

#[test]
fn lineage_union_overlap_detects_inherited_ancestor_file_collisions() {
    let mut rec = make_record(
        "anc-1",
        &["src/shared_types.rs"],
        &["src/shared_types.rs"],
        true,
        1_700_002_000,
    );
    rec.conflict_files = vec!["src/shared_types.rs".to_string()];

    let predictor = ConflictRiskPredictor::from_records(&[rec]);

    let task_a = CandidateTask {
        id: "t-a".to_string(),
        title: "Feature A".to_string(),
        target_files: vec!["src/feat_a.rs".to_string()],
        lineage_files: vec!["./src/shared_types.rs".to_string()],
        priority: 0,
    };
    let task_b = CandidateTask {
        id: "t-b".to_string(),
        title: "Feature B".to_string(),
        target_files: vec!["src/feat_b.rs".to_string()],
        lineage_files: vec!["src/shared_types.rs".to_string()],
        priority: 0,
    };

    let risk = predictor.score_candidate_pair(&task_a, &task_b);
    assert!(risk.lineage_union_overlap > 0.0);
    assert_eq!(risk.overlapping_files, vec!["src/shared_types.rs"]);
    assert!(risk.score > 0.80);

    let plan = plan_execution_queue(&[task_a, task_b], &predictor, 0.50);
    assert_eq!(plan.waves.len(), 2);
}

#[test]
fn three_way_hotspot_clique_partitions_into_three_sequential_waves() {
    let mut rec = make_record(
        "clique-1",
        &["src/core.rs"],
        &["src/core.rs"],
        true,
        1_700_003_000,
    );
    rec.conflict_files = vec!["src/core.rs".to_string()];

    let predictor = ConflictRiskPredictor::from_records(&[rec]);

    let candidates = vec![
        CandidateTask {
            id: "c1".to_string(),
            title: "Core 1".to_string(),
            target_files: vec!["src/core.rs".to_string()],
            lineage_files: vec![],
            priority: 1,
        },
        CandidateTask {
            id: "c2".to_string(),
            title: "Core 2".to_string(),
            target_files: vec!["src/core.rs".to_string()],
            lineage_files: vec![],
            priority: 1,
        },
        CandidateTask {
            id: "c3".to_string(),
            title: "Core 3".to_string(),
            target_files: vec!["src/core.rs".to_string()],
            lineage_files: vec![],
            priority: 1,
        },
        CandidateTask {
            id: "indep".to_string(),
            title: "Independent".to_string(),
            target_files: vec!["src/leaf.rs".to_string()],
            lineage_files: vec![],
            priority: 0,
        },
    ];

    let plan = plan_execution_queue(&candidates, &predictor, 0.50);
    assert_eq!(plan.waves.len(), 3);
    assert!(plan.waves[0].task_ids.contains(&"indep".to_string()));
}
