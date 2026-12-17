use agh_core::error::AghError;
use agh_core::git_exec::{GitRepo, init_test_repo};
use agh_core::types::{
    AccessMode, AdmissionDecision, ChangeIntent, LineRange, ResourceRef, ScopeOperation,
    now_unix_secs,
};
use agh_intent::admission::AdmissionEngine;
use std::collections::BTreeMap;

fn setup_engine() -> (tempfile::TempDir, GitRepo, AdmissionEngine, String) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let head_oid = repo.rev_parse_opt("HEAD").expect("HEAD commit oid");
    let engine = AdmissionEngine::new(repo.clone());
    (tmp, repo, engine, head_oid)
}

fn make_intent(
    id: &str,
    base_commit: &str,
    committed_ops: Vec<ScopeOperation>,
    contingent_ops: Vec<ScopeOperation>,
    dependencies: Vec<&str>,
) -> ChangeIntent {
    ChangeIntent {
        id: id.to_string(),
        owner: format!("agent-{id}"),
        task: format!("task-{id}"),
        base_commit: base_commit.to_string(),
        version: 1,
        fencing_token: 0,
        committed_ops,
        contingent_ops,
        dependencies: dependencies.into_iter().map(str::to_string).collect(),
        stale: false,
        lease_expires_at: now_unix_secs() + 3600,
        metadata: BTreeMap::new(),
    }
}

fn write_file(path: &str) -> ScopeOperation {
    ScopeOperation {
        mode: AccessMode::Write,
        resource: ResourceRef::File {
            path: path.to_string(),
        },
    }
}

fn write_region(path: &str, start: u32, end: u32) -> ScopeOperation {
    ScopeOperation {
        mode: AccessMode::Write,
        resource: ResourceRef::Region {
            path: path.to_string(),
            range: LineRange { start, end },
        },
    }
}

fn contract_op(mode: AccessMode, symbol: &str, sig_hash: &str) -> ScopeOperation {
    ScopeOperation {
        mode,
        resource: ResourceRef::Contract {
            symbol: symbol.to_string(),
            signature_hash: sig_hash.to_string(),
        },
    }
}

#[test]
fn disjoint_files_admitted_as_independent() {
    let (_tmp, repo, engine, head) = setup_engine();

    let a = make_intent(
        "intent-a",
        &head,
        vec![write_file("src/a.rs")],
        vec![],
        vec![],
    );
    let b = make_intent(
        "intent-b",
        &head,
        vec![write_file("src/b.rs")],
        vec![],
        vec![],
    );

    let res_a = engine.admit(a).expect("admit a");
    assert!(res_a.admitted);
    assert_eq!(res_a.decision, AdmissionDecision::Independent);
    assert_eq!(res_a.intent.fencing_token, 1);

    let res_b = engine.admit(b).expect("admit b");
    assert!(res_b.admitted);
    assert_eq!(res_b.decision, AdmissionDecision::Independent);
    assert!(res_b.intent.fencing_token > res_a.intent.fencing_token);

    // Persisted under refs/agh/intents/* without polluting main history.
    let stored = engine.list_intents().expect("list_intents");
    assert_eq!(stored.len(), 2);
    let log = repo.run(&["log", "--oneline"]).expect("git log");
    assert_eq!(log.lines().count(), 1);
}

#[test]
fn same_file_disjoint_regions_admitted_as_parallel_with_constraint() {
    let (_tmp, _repo, engine, head) = setup_engine();

    let a = make_intent(
        "region-a",
        &head,
        vec![write_region("src/lib.rs", 1, 20)],
        vec![],
        vec![],
    );
    let b = make_intent(
        "region-b",
        &head,
        vec![write_region("src/lib.rs", 25, 45)],
        vec![],
        vec![],
    );

    let out_a = engine.admit(a).expect("admit a");
    assert!(out_a.admitted);
    assert_eq!(out_a.decision, AdmissionDecision::Independent);

    let out_b = engine.admit(b).expect("admit b");
    assert!(out_b.admitted);
    assert_eq!(out_b.decision, AdmissionDecision::ParallelWithConstraint);
    assert_eq!(out_b.constraints.len(), 1);
    assert_eq!(out_b.constraints[0].peer_intent_id, "region-a");
    assert_eq!(out_b.constraints[0].path, "src/lib.rs");
}

#[test]
fn overlapping_regions_and_broad_file_write_return_serialize() {
    let (_tmp, _repo, engine, head) = setup_engine();

    let a = make_intent(
        "writer-a",
        &head,
        vec![write_region("src/engine.rs", 10, 30)],
        vec![],
        vec![],
    );
    assert!(engine.admit(a).expect("admit a").admitted);

    // Overlapping region write (boundary line 30 overlaps) -> Serialize
    let overlapping = make_intent(
        "writer-b",
        &head,
        vec![write_region("src/engine.rs", 30, 50)],
        vec![],
        vec![],
    );
    let out_overlap = engine.admit(overlapping).expect("admit overlapping");
    assert!(!out_overlap.admitted);
    assert_eq!(out_overlap.decision, AdmissionDecision::Serialize);
    assert!(engine.get_intent("writer-b").expect("get").is_none());

    // Broad File write overlapping existing Region write -> Serialize
    let broad = make_intent(
        "writer-broad",
        &head,
        vec![write_file("src/engine.rs")],
        vec![],
        vec![],
    );
    let out_broad = engine.admit(broad).expect("admit broad");
    assert!(!out_broad.admitted);
    assert_eq!(out_broad.decision, AdmissionDecision::Serialize);
    assert!(engine.get_intent("writer-broad").expect("get").is_none());
}

#[test]
fn shared_contract_read_and_producer_edges() {
    let (_tmp, _repo, engine, head) = setup_engine();

    let reader_1 = make_intent(
        "reader-1",
        &head,
        vec![contract_op(AccessMode::Read, "agh::ApiV1", "sha256:abc")],
        vec![],
        vec![],
    );
    assert!(engine.admit(reader_1).expect("admit reader-1").admitted);

    // Second reader on same contract with same signature hash -> CompatibleOverlap
    let reader_2 = make_intent(
        "reader-2",
        &head,
        vec![contract_op(AccessMode::Read, "agh::ApiV1", "sha256:abc")],
        vec![],
        vec![],
    );
    let out_r2 = engine.admit(reader_2).expect("admit reader-2");
    assert!(out_r2.admitted);
    assert_eq!(out_r2.decision, AdmissionDecision::CompatibleOverlap);

    // Producer mutating the same contract -> ContractDependency
    let producer = make_intent(
        "producer-1",
        &head,
        vec![contract_op(AccessMode::Write, "agh::ApiV1", "sha256:abc")],
        vec![],
        vec![],
    );
    let out_prod = engine.admit(producer).expect("admit producer-1");
    assert!(out_prod.admitted);
    assert_eq!(out_prod.decision, AdmissionDecision::ContractDependency);

    // Second concurrent producer on same contract -> Serialize
    let producer_2 = make_intent(
        "producer-2",
        &head,
        vec![contract_op(AccessMode::Write, "agh::ApiV1", "sha256:abc")],
        vec![],
        vec![],
    );
    let out_prod2 = engine.admit(producer_2).expect("admit producer-2");
    assert!(!out_prod2.admitted);
    assert_eq!(out_prod2.decision, AdmissionDecision::Serialize);
}

#[test]
fn cyclic_dependency_and_invalid_base_commit_return_reject() {
    let (_tmp, _repo, engine, head) = setup_engine();

    // Missing / invalid base_commit -> Reject
    let bad_base = make_intent(
        "bad-base",
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        vec![write_file("src/x.rs")],
        vec![],
        vec![],
    );
    let out_bad = engine.admit(bad_base).expect("admit bad_base");
    assert!(!out_bad.admitted);
    assert_eq!(out_bad.decision, AdmissionDecision::Reject);
    assert!(engine.get_intent("bad-base").expect("get").is_none());

    // Self-dependency -> Reject
    let self_dep = make_intent(
        "self-loop",
        &head,
        vec![write_file("src/self.rs")],
        vec![],
        vec!["self-loop"],
    );
    let out_self = engine.admit(self_dep).expect("admit self_dep");
    assert!(!out_self.admitted);
    assert_eq!(out_self.decision, AdmissionDecision::Reject);

    // 3-node transitive cycle: A -> B, B -> C, C -> A
    let a = make_intent(
        "cycle-a",
        &head,
        vec![write_file("src/cycle_a.rs")],
        vec![],
        vec!["cycle-b"],
    );
    let b = make_intent(
        "cycle-b",
        &head,
        vec![write_file("src/cycle_b.rs")],
        vec![],
        vec!["cycle-c"],
    );
    let c = make_intent(
        "cycle-c",
        &head,
        vec![write_file("src/cycle_c.rs")],
        vec![],
        vec!["cycle-a"],
    );

    assert!(engine.admit(a).expect("admit a").admitted);
    assert!(engine.admit(b).expect("admit b").admitted);

    let out_c = engine.admit(c).expect("admit c");
    assert!(!out_c.admitted);
    assert_eq!(out_c.decision, AdmissionDecision::Reject);
    assert!(engine.get_intent("cycle-c").expect("get").is_none());
}

#[test]
fn promote_contingent_scope_succeeds_atomically() {
    let (_tmp, _repo, engine, head) = setup_engine();

    let contingent_region = ResourceRef::Region {
        path: "src/shared.rs".to_string(),
        range: LineRange { start: 30, end: 50 },
    };

    let intent_a = make_intent(
        "promo-a",
        &head,
        vec![write_region("src/shared.rs", 1, 20)],
        vec![ScopeOperation {
            mode: AccessMode::Write,
            resource: contingent_region.clone(),
        }],
        vec![],
    );
    let out_a = engine.admit(intent_a).expect("admit promo-a");
    assert!(out_a.admitted);
    let initial_version = out_a.intent.version;
    let initial_token = out_a.intent.fencing_token;

    // Peer edits a completely non-overlapping region (60..80).
    let intent_b = make_intent(
        "promo-b",
        &head,
        vec![write_region("src/shared.rs", 60, 80)],
        vec![],
        vec![],
    );
    let out_b = engine.admit(intent_b).expect("admit promo-b");
    assert!(out_b.admitted);
    assert_eq!(out_b.decision, AdmissionDecision::ParallelWithConstraint);

    // Promote A's contingent region (30..50): still disjoint from B (60..80), so admitted!
    let promoted = engine
        .promote_contingent_scope("promo-a", &contingent_region)
        .expect("promote_contingent_scope");
    assert!(promoted.admitted);
    assert_eq!(promoted.decision, AdmissionDecision::ParallelWithConstraint);
    assert_eq!(promoted.intent.version, initial_version + 1);
    assert!(promoted.intent.fencing_token > out_b.intent.fencing_token);
    assert!(promoted.intent.fencing_token > initial_token);
    assert!(promoted.intent.contingent_ops.is_empty());
    assert_eq!(promoted.intent.committed_ops.len(), 2);

    // Verify persisted state matches promoted intent.
    let persisted = engine
        .get_intent("promo-a")
        .expect("get")
        .expect("promo-a exists");
    assert_eq!(persisted, promoted.intent);
}

#[test]
fn promote_contingent_scope_denied_leaves_prior_intent_unchanged() {
    let (_tmp, _repo, engine, head) = setup_engine();

    let contingent_region = ResourceRef::Region {
        path: "src/shared.rs".to_string(),
        range: LineRange { start: 30, end: 50 },
    };

    // A declares 30..50 only as contingent -> does NOT reserve write ownership initially.
    let intent_a = make_intent(
        "deny-a",
        &head,
        vec![write_region("src/shared.rs", 1, 20)],
        vec![ScopeOperation {
            mode: AccessMode::Write,
            resource: contingent_region.clone(),
        }],
        vec![],
    );
    let out_a = engine.admit(intent_a).expect("admit deny-a");
    assert!(out_a.admitted);

    // B commits a write to 35..55 -> admitted as ParallelWithConstraint because A's 30..50 is contingent!
    let intent_b = make_intent(
        "deny-b",
        &head,
        vec![write_region("src/shared.rs", 35, 55)],
        vec![],
        vec![],
    );
    let out_b = engine.admit(intent_b).expect("admit deny-b");
    assert!(out_b.admitted);
    assert_eq!(out_b.decision, AdmissionDecision::ParallelWithConstraint);

    // Now A attempts to promote 30..50 -> overlaps B's committed 35..55 -> Serialize (denied)!
    let denied = engine
        .promote_contingent_scope("deny-a", &contingent_region)
        .expect("promote_contingent_scope denied");
    assert!(!denied.admitted);
    assert_eq!(denied.decision, AdmissionDecision::Serialize);
    assert_eq!(denied.intent, out_a.intent);

    // Persisted intent A must be byte-for-byte unchanged.
    let persisted_a = engine
        .get_intent("deny-a")
        .expect("get")
        .expect("deny-a exists");
    assert_eq!(persisted_a.version, out_a.intent.version);
    assert_eq!(persisted_a.fencing_token, out_a.intent.fencing_token);
    assert_eq!(persisted_a.committed_ops, out_a.intent.committed_ops);
    assert_eq!(persisted_a.contingent_ops, out_a.intent.contingent_ops);

    // Requesting an undeclared resource fails closed with ScopeViolation.
    let undeclared = ResourceRef::File {
        path: "src/secret.rs".to_string(),
    };
    let err = engine
        .promote_contingent_scope("deny-a", &undeclared)
        .expect_err("undeclared resource must fail closed");
    assert!(matches!(err, AghError::ScopeViolation(_)));
}

#[test]
fn propagate_staleness_marks_transitive_dependents() {
    let (_tmp, _repo, engine, head) = setup_engine();

    // Producer A mutates contract "ApiV2".
    let a = make_intent(
        "node-a",
        &head,
        vec![
            write_file("src/a.rs"),
            contract_op(AccessMode::Write, "ApiV2", "h1"),
        ],
        vec![],
        vec![],
    );
    // B explicitly depends on A.
    let b = make_intent(
        "node-b",
        &head,
        vec![write_file("src/b.rs")],
        vec![],
        vec!["node-a"],
    );
    // C explicitly depends on B (transitive dependent of A).
    let c = make_intent(
        "node-c",
        &head,
        vec![write_file("src/c.rs")],
        vec![],
        vec!["node-b"],
    );
    // D reads contract "ApiV2" produced by A (implicit contract dependent).
    let d = make_intent(
        "node-d",
        &head,
        vec![
            write_file("src/d.rs"),
            contract_op(AccessMode::Read, "ApiV2", "h1"),
        ],
        vec![],
        vec![],
    );
    // E is completely unrelated.
    let e = make_intent(
        "node-e",
        &head,
        vec![write_file("src/e.rs")],
        vec![],
        vec![],
    );

    assert!(engine.admit(a).expect("admit a").admitted);
    assert!(engine.admit(b).expect("admit b").admitted);
    assert!(engine.admit(c).expect("admit c").admitted);
    assert!(engine.admit(d).expect("admit d").admitted);
    assert!(engine.admit(e).expect("admit e").admitted);

    let staled = engine
        .propagate_staleness("node-a")
        .expect("propagate_staleness");
    assert_eq!(staled, vec!["node-b", "node-c", "node-d"]);

    assert!(!engine.get_intent("node-a").unwrap().unwrap().stale);
    assert!(engine.get_intent("node-b").unwrap().unwrap().stale);
    assert!(engine.get_intent("node-c").unwrap().unwrap().stale);
    assert!(engine.get_intent("node-d").unwrap().unwrap().stale);
    assert!(!engine.get_intent("node-e").unwrap().unwrap().stale);

    // Second propagation is idempotent (no newly staled intents).
    let staled_again = engine
        .propagate_staleness("node-a")
        .expect("propagate_staleness again");
    assert!(staled_again.is_empty());
}
