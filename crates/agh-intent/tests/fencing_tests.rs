use agh_core::error::AghError;
use agh_core::git_exec::init_test_repo;
use agh_core::types::{AccessMode, ChangeIntent, LineRange, ResourceRef, ScopeOperation};
use agh_intent::fencing::{
    FencingAuthority, MutationKind, ScopeGuard, map_hunk_to_base_range, parse_unified_diff_hunks,
};
use std::collections::BTreeMap;

fn make_intent(
    id: &str,
    fencing_token: u64,
    lease_expires_at: u64,
    committed_ops: Vec<ScopeOperation>,
    contingent_ops: Vec<ScopeOperation>,
) -> ChangeIntent {
    ChangeIntent {
        id: id.to_string(),
        owner: "worker-1".to_string(),
        task: "phase-3-2 fencing verification".to_string(),
        base_commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
        version: 1,
        fencing_token,
        committed_ops,
        contingent_ops,
        dependencies: Vec::new(),
        stale: false,
        lease_expires_at,
        metadata: BTreeMap::new(),
    }
}

#[test]
fn monotonic_fencing_token_enforcement_and_persistence() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let authority = FencingAuthority::from_repo(&repo);

    let t1 = authority.issue_token("intent-15").expect("issue t1");
    let t2 = authority.issue_token("intent-15").expect("issue t2");
    let t3 = authority.issue_token("src/lib.rs").expect("issue t3");
    let t4 = authority.issue_token("intent-15").expect("issue t4");

    assert_eq!(t1, 1);
    assert_eq!(t2, 2);
    assert_eq!(t3, 3);
    assert_eq!(t4, 4);
    assert!(authority.state_path().exists());

    // Reload from disk to verify persistence in `.git/agh/fencing.json`.
    let reloaded = FencingAuthority::from_repo(&repo);
    assert_eq!(
        reloaded.current_token("intent-15").expect("current"),
        Some(4)
    );
    assert_eq!(
        reloaded.current_token("src/lib.rs").expect("current"),
        Some(3)
    );

    // Stale token is rejected with StaleFencingToken.
    let err = reloaded
        .verify_token("intent-15", t2)
        .expect_err("stale token must fail");
    match err {
        AghError::StaleFencingToken { expected, actual } => {
            assert_eq!(expected, 4);
            assert_eq!(actual, 2);
        }
        other => panic!("expected StaleFencingToken, got {other:?}"),
    }

    // Current token passes.
    assert_eq!(reloaded.verify_token("intent-15", t4).expect("valid"), 4);

    // ScopeGuard also rejects a stale presented token directly against ChangeIntent.
    let intent = make_intent(
        "intent-15",
        t4,
        2_000,
        vec![ScopeOperation {
            mode: AccessMode::Write,
            resource: ResourceRef::File {
                path: "src/lib.rs".to_string(),
            },
        }],
        vec![],
    );

    let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -5,1 +5,1 @@
-let a = 1;
+let a = 2;
";

    let err = ScopeGuard::verify_mutation(&intent, t1, 1_500, diff)
        .expect_err("stale token must be rejected by ScopeGuard");
    assert!(matches!(
        err,
        AghError::StaleFencingToken {
            expected: 4,
            actual: 1
        }
    ));

    // Authority-backed verification catches a superseded intent even if the
    // caller passes an outdated ChangeIntent snapshot carrying an old token.
    let old_snapshot = make_intent(
        "intent-15",
        t2,
        2_000,
        vec![ScopeOperation {
            mode: AccessMode::Write,
            resource: ResourceRef::File {
                path: "src/lib.rs".to_string(),
            },
        }],
        vec![],
    );
    let err = ScopeGuard::verify_mutation_with_authority(&reloaded, &old_snapshot, t2, 1_500, diff)
        .expect_err("authority must reject superseded token");
    assert!(matches!(
        err,
        AghError::StaleFencingToken {
            expected: 4,
            actual: 2
        }
    ));
}

#[test]
fn expired_lease_is_rejected_fail_closed() {
    let intent = make_intent(
        "intent-lease",
        3,
        1_000,
        vec![ScopeOperation {
            mode: AccessMode::Write,
            resource: ResourceRef::File {
                path: "src/app.rs".to_string(),
            },
        }],
        vec![],
    );

    let diff = "\
diff --git a/src/app.rs b/src/app.rs
--- a/src/app.rs
+++ b/src/app.rs
@@ -1,1 +1,1 @@
-old
+new
";

    // Exact expiration boundary (now == lease_expires_at) is fail-closed.
    let err = ScopeGuard::verify_mutation(&intent, 3, 1_000, diff)
        .expect_err("expired lease at boundary must fail");
    match err {
        AghError::ScopeViolation(msg) => {
            assert!(msg.contains("lease expired"), "unexpected message: {msg}");
        }
        other => panic!("expected ScopeViolation, got {other:?}"),
    }

    // Past expiration timestamp also fails.
    let err =
        ScopeGuard::verify_mutation(&intent, 3, 1_500, diff).expect_err("expired lease must fail");
    assert!(matches!(err, AghError::ScopeViolation(_)));
}

#[test]
fn allowed_in_bounds_diff_passes_with_context_lines() {
    let intent = make_intent(
        "intent-ok",
        2,
        5_000,
        vec![
            ScopeOperation {
                mode: AccessMode::Write,
                resource: ResourceRef::Region {
                    path: "src/engine.rs".to_string(),
                    range: LineRange { start: 12, end: 15 },
                },
            },
            ScopeOperation {
                mode: AccessMode::Extend,
                resource: ResourceRef::File {
                    path: "src/new_module.rs".to_string(),
                },
            },
        ],
        vec![],
    );

    // Standard `git diff -U3`: context lines 10..=12 and 14..=16 surround a single
    // edited line at base line 13, which is inside the declared 12..=15 region.
    let diff = "\
diff --git a/src/engine.rs b/src/engine.rs
--- a/src/engine.rs
+++ b/src/engine.rs
@@ -10,7 +10,7 @@ fn run() {
     let x = 10;
     let y = 11;
     let z = 12;
-    let target = old_value();
+    let target = new_value();
     let a = 14;
     let b = 15;
     let c = 16;
diff --git a/src/new_module.rs b/src/new_module.rs
new file mode 100644
--- /dev/null
+++ b/src/new_module.rs
@@ -0,0 +1,2 @@
+pub fn helper() {}
+pub fn helper2() {}
";

    let report =
        ScopeGuard::verify_mutation(&intent, 2, 4_000, diff).expect("in-bounds diff must pass");
    assert_eq!(report.intent_id, "intent-ok");
    assert_eq!(report.verified_token, 2);
    assert_eq!(report.hunks_checked, 2);
    assert_eq!(
        report.touched_files,
        vec!["src/engine.rs".to_string(), "src/new_module.rs".to_string()]
    );
    assert_eq!(report.hunks[0].old_start, 13);
    assert_eq!(report.hunks[0].old_end, 13);
    assert_eq!(report.hunks[0].kind, MutationKind::Modify);
    assert_eq!(report.hunks[1].kind, MutationKind::Add);
}

#[test]
fn undeclared_one_line_edit_is_rejected_fail_closed() {
    let intent = make_intent(
        "intent-strict",
        5,
        5_000,
        vec![
            ScopeOperation {
                mode: AccessMode::Write,
                resource: ResourceRef::Region {
                    path: "src/allowed.rs".to_string(),
                    range: LineRange { start: 10, end: 20 },
                },
            },
            ScopeOperation {
                mode: AccessMode::Read,
                resource: ResourceRef::File {
                    path: "src/readonly.rs".to_string(),
                },
            },
        ],
        vec![],
    );

    // 1. Single undeclared 1-line edit in an unrelated file.
    let undeclared_file_diff = "\
diff --git a/src/allowed.rs b/src/allowed.rs
--- a/src/allowed.rs
+++ b/src/allowed.rs
@@ -12,1 +12,1 @@
-let ok = 1;
+let ok = 2;
diff --git a/src/secret.rs b/src/secret.rs
--- a/src/secret.rs
+++ b/src/secret.rs
@@ -42,1 +42,1 @@
-const GUARD: bool = true;
+const GUARD: bool = false;
";
    let err = ScopeGuard::verify_mutation(&intent, 5, 4_000, undeclared_file_diff)
        .expect_err("undeclared 1-line edit in another file must be blocked");
    match err {
        AghError::ScopeViolation(msg) => {
            assert!(
                msg.contains("src/secret.rs"),
                "expected path in error: {msg}"
            );
            assert!(
                msg.contains("42..=42"),
                "expected base range in error: {msg}"
            );
            assert!(
                !msg.contains("promotion hint"),
                "non-contingent file must not include promotion hint: {msg}"
            );
        }
        other => panic!("expected ScopeViolation, got {other:?}"),
    }

    // 2. Single 1-line edit just outside the declared region (line 21 > 20).
    let out_of_range_diff = "\
diff --git a/src/allowed.rs b/src/allowed.rs
--- a/src/allowed.rs
+++ b/src/allowed.rs
@@ -21,1 +21,1 @@
-let outside = 0;
+let outside = 1;
";
    let err = ScopeGuard::verify_mutation(&intent, 5, 4_000, out_of_range_diff)
        .expect_err("edit outside declared region must be blocked");
    assert!(matches!(err, AghError::ScopeViolation(_)));

    // 3. Single 1-line edit to a Read-only declared file must be blocked.
    let readonly_diff = "\
diff --git a/src/readonly.rs b/src/readonly.rs
--- a/src/readonly.rs
+++ b/src/readonly.rs
@@ -3,1 +3,1 @@
-pub const VERSION: u32 = 1;
+pub const VERSION: u32 = 2;
";
    let err = ScopeGuard::verify_mutation(&intent, 5, 4_000, readonly_diff)
        .expect_err("write to read-only op must be blocked");
    assert!(matches!(err, AghError::ScopeViolation(_)));
}

#[test]
fn contingent_matching_edit_returns_promotion_hint() {
    let intent = make_intent(
        "intent-promote-42",
        7,
        9_000,
        vec![ScopeOperation {
            mode: AccessMode::Write,
            resource: ResourceRef::File {
                path: "src/core.rs".to_string(),
            },
        }],
        vec![ScopeOperation {
            mode: AccessMode::Write,
            resource: ResourceRef::Region {
                path: "src/config.rs".to_string(),
                range: LineRange { start: 1, end: 30 },
            },
        }],
    );

    let contingent_diff = "\
diff --git a/src/config.rs b/src/config.rs
--- a/src/config.rs
+++ b/src/config.rs
@@ -14,1 +14,1 @@
-pub const TIMEOUT_MS: u64 = 1000;
+pub const TIMEOUT_MS: u64 = 2500;
";

    let err = ScopeGuard::verify_mutation(&intent, 7, 5_000, contingent_diff)
        .expect_err("contingent edit must still be blocked until promoted");
    match err {
        AghError::ScopeViolation(msg) => {
            assert!(msg.contains("src/config.rs"), "missing path: {msg}");
            assert!(
                msg.contains("promotion hint"),
                "missing promotion hint in error: {msg}"
            );
            assert!(
                msg.contains("contingent_ops"),
                "missing contingent_ops mention in error: {msg}"
            );
            assert!(
                msg.contains("intent-promote-42"),
                "missing intent id in promotion hint: {msg}"
            );
        }
        other => panic!("expected ScopeViolation with promotion hint, got {other:?}"),
    }
}

#[test]
fn parse_hunks_and_conservative_base_range_mapper() {
    let diff = "\
diff --git a/src/delete_me.rs b/src/delete_me.rs
deleted file mode 100644
--- a/src/delete_me.rs
+++ /dev/null
@@ -1,3 +0,0 @@
-line 1
-line 2
-line 3
diff --git a/src/insert.rs b/src/insert.rs
--- a/src/insert.rs
+++ b/src/insert.rs
@@ -8,0 +9,2 @@
+inserted 1
+inserted 2
diff --git a/src/old_name.rs b/src/new_name.rs
similarity index 100%
rename from src/old_name.rs
rename to src/new_name.rs
";

    let hunks = parse_unified_diff_hunks(diff);
    assert_eq!(hunks.len(), 3);

    assert_eq!(hunks[0].path, "src/delete_me.rs");
    assert_eq!(hunks[0].kind, MutationKind::Delete);
    assert_eq!(
        map_hunk_to_base_range(&hunks[0]),
        LineRange { start: 1, end: 3 }
    );

    assert_eq!(hunks[1].path, "src/insert.rs");
    assert_eq!(hunks[1].kind, MutationKind::Add);
    assert_eq!(
        map_hunk_to_base_range(&hunks[1]),
        LineRange { start: 8, end: 8 }
    );

    assert_eq!(hunks[2].path, "src/new_name.rs");
    assert_eq!(hunks[2].old_path.as_deref(), Some("src/old_name.rs"));
    assert!(hunks[2].is_rename);
    assert_eq!(
        map_hunk_to_base_range(&hunks[2]),
        LineRange { start: 1, end: 1 }
    );
}
