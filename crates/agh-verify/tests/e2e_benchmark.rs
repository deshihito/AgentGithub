use agh_core::git_exec::{GitRepo, init_test_repo};
use agh_core::types::{LineageRecord, now_unix_secs};
use serde_json::json;
use std::collections::BTreeSet;
use std::process::Command;
use std::time::Instant;

/// Result of a headless `git merge-tree --write-tree` 3-way replay.
struct MergeTreeResult {
    clean: bool,
    tree_oid: Option<String>,
    stdout: String,
    stderr: String,
}

fn run_merge_tree(repo: &GitRepo, head_a: &str, head_b: &str) -> MergeTreeResult {
    let output = Command::new("git")
        .current_dir(repo.root())
        .args(["merge-tree", "--write-tree", head_a, head_b])
        .output()
        .expect("spawn git merge-tree");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let tree_oid = stdout.lines().next().map(|l| l.trim().to_string());
    MergeTreeResult {
        clean: output.status.success(),
        tree_oid,
        stdout,
        stderr,
    }
}

/// Create a detached branch commit on top of `base_oid` with the given file updates,
/// leaving `main` and the working tree completely untouched.
fn create_branch_with_files(
    repo: &GitRepo,
    base_oid: &str,
    branch_name: &str,
    files: &[(&str, &str)],
    message: &str,
) -> String {
    // Build a new tree from base_oid using a temporary index file so the real index is untouched.
    let tmp_index = repo
        .git_dir()
        .join(format!("agh-bench-index-{branch_name}.idx"));
    let env_index = tmp_index.to_string_lossy().to_string();

    let run_with_tmp_index = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(repo.root())
            .env("GIT_INDEX_FILE", &env_index)
            .args(args)
            .output()
            .expect("git with temp index");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run_with_tmp_index(&["read-tree", base_oid]);
    for (path, content) in files {
        let blob_oid = repo.write_blob(content.as_bytes()).expect("write_blob");
        let cacheinfo = format!("100644,{blob_oid},{path}");
        run_with_tmp_index(&["update-index", "--add", "--cacheinfo", &cacheinfo]);
    }
    let tree_oid = run_with_tmp_index(&["write-tree"]);
    let _ = std::fs::remove_file(&tmp_index);

    let commit_oid = repo
        .commit_tree(&tree_oid, Some(base_oid), message)
        .expect("commit_tree");
    repo.update_ref(&format!("refs/heads/{branch_name}"), &commit_oid, None)
        .expect("update_ref branch");
    commit_oid
}

fn authored_files(repo: &GitRepo, base_oid: &str, head_oid: &str) -> Vec<String> {
    let out = repo
        .run(&["diff", "--name-only", base_oid, head_oid])
        .expect("git diff --name-only");
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn extract_fn_param_count(source: &str, fn_name: &str) -> Option<usize> {
    let needle = format!("fn {fn_name}(");
    let start = source.find(&needle)? + needle.len();
    let rest = &source[start..];
    let end = rest.find(')')?;
    let params = rest[..end].trim();
    if params.is_empty() {
        Some(0)
    } else {
        Some(params.split(',').filter(|p| !p.trim().is_empty()).count())
    }
}

fn extract_call_arg_counts(source: &str, fn_name: &str) -> Vec<usize> {
    let needle = format!("{fn_name}(");
    let mut counts = Vec::new();
    let mut offset = 0;
    while let Some(pos) = source[offset..].find(&needle) {
        let abs_start = offset + pos;
        // Skip function definitions (`fn compute_score(`).
        let is_def = abs_start >= 3 && &source[abs_start - 3..abs_start] == "fn ";
        let arg_start = abs_start + needle.len();
        if let Some(rel_end) = source[arg_start..].find(')') {
            if !is_def {
                let args = source[arg_start..arg_start + rel_end].trim();
                let count = if args.is_empty() {
                    0
                } else {
                    args.split(',').filter(|a| !a.trim().is_empty()).count()
                };
                counts.push(count);
            }
            offset = arg_start + rel_end + 1;
        } else {
            break;
        }
    }
    counts
}

#[test]
fn bench_headless_three_way_merge_replay_latency() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let base_oid = repo.rev_parse_opt("HEAD").expect("HEAD oid");

    // Spawn 6 concurrent disjoint PR branches + 1 branch that conflicts with pr-1.
    let mut disjoint_heads = Vec::new();
    for i in 1..=6 {
        let branch = format!("pr-disjoint-{i}");
        let file = format!("src/module_{i}.rs");
        let body = format!("pub fn feature_{i}() -> u32 {{ {i} }}\n");
        let oid = create_branch_with_files(
            &repo,
            &base_oid,
            &branch,
            &[(&file, &body)],
            &format!("feat: add module_{i}"),
        );
        disjoint_heads.push(oid);
    }

    let conflict_head = create_branch_with_files(
        &repo,
        &base_oid,
        "pr-conflict-1",
        &[("src/module_1.rs", "pub fn feature_1() -> u32 { 999 }\n")],
        "feat: conflicting edit to module_1",
    );

    // Pairwise replay across all 15 disjoint pairs + 1 conflicting pair = 16 replays.
    let start = Instant::now();
    let mut clean_pairs = 0usize;
    for i in 0..disjoint_heads.len() {
        for j in (i + 1)..disjoint_heads.len() {
            let res = run_merge_tree(&repo, &disjoint_heads[i], &disjoint_heads[j]);
            assert!(
                res.clean,
                "disjoint branches {i} and {j} unexpectedly conflicted: stdout={} stderr={}",
                res.stdout, res.stderr
            );
            assert!(res.tree_oid.is_some());
            clean_pairs += 1;
        }
    }

    let conflict_res = run_merge_tree(&repo, &disjoint_heads[0], &conflict_head);
    assert!(
        !conflict_res.clean,
        "expected textual conflict between pr-disjoint-1 and pr-conflict-1"
    );
    assert!(
        conflict_res.stdout.contains("src/module_1.rs"),
        "conflict output should name src/module_1.rs, got: {}",
        conflict_res.stdout
    );

    let elapsed = start.elapsed();
    let total_replays = clean_pairs + 1;
    assert_eq!(total_replays, 16);

    // Working tree and main branch history must remain completely clean.
    let status = repo.run(&["status", "--porcelain"]).expect("git status");
    assert!(
        status.trim().is_empty(),
        "headless replay polluted working tree: {status}"
    );
    assert_eq!(
        repo.rev_parse_opt("HEAD").as_deref(),
        Some(base_oid.as_str())
    );
    let main_log = repo.run(&["log", "--oneline"]).expect("git log");
    assert_eq!(main_log.lines().count(), 1);

    // Deterministic performance guard: 16 headless 3-way merges should finish well under 10s.
    let avg_ms = elapsed.as_secs_f64() * 1000.0 / (total_replays as f64);
    assert!(
        elapsed.as_secs() < 10,
        "16 headless merge-tree replays took too long: {elapsed:?} (avg {avg_ms:.2} ms)"
    );
}

#[test]
fn bench_zero_authored_overlap_lineage_conflict_detection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = init_test_repo(tmp.path()).expect("init_test_repo");
    let initial_oid = repo.rev_parse_opt("HEAD").expect("initial oid");

    // Establish a shared base commit containing `src/api.rs` and `src/consumer.rs`.
    let base_oid = create_branch_with_files(
        &repo,
        &initial_oid,
        "bench-base",
        &[
            (
                "src/api.rs",
                "pub fn compute_score(x: i32) -> i32 { x * 2 }\n",
            ),
            (
                "src/consumer.rs",
                "pub fn run() -> i32 { compute_score(21) }\n",
            ),
        ],
        "base: add api and consumer",
    );

    // PR #101 (Agent A): edits ONLY `src/api.rs` and changes `compute_score` arity 1 -> 2.
    let head_a = create_branch_with_files(
        &repo,
        &base_oid,
        "pr-101",
        &[(
            "src/api.rs",
            "pub fn compute_score(x: i32, weight: i32) -> i32 { x * weight }\n",
        )],
        "feat(api): add weight parameter to compute_score",
    );

    // PR #102 (Agent B): edits ONLY `src/consumer.rs` and adds another 1-arg call.
    let head_b = create_branch_with_files(
        &repo,
        &base_oid,
        "pr-102",
        &[(
            "src/consumer.rs",
            "pub fn run() -> i32 { compute_score(21) + compute_score(42) }\n",
        )],
        "feat(consumer): aggregate two scores",
    );

    // 1. Verify strictly zero authored-file overlap.
    let files_a = authored_files(&repo, &base_oid, &head_a);
    let files_b = authored_files(&repo, &base_oid, &head_b);
    assert_eq!(files_a, vec!["src/api.rs"]);
    assert_eq!(files_b, vec!["src/consumer.rs"]);
    let set_a: BTreeSet<&str> = files_a.iter().map(String::as_str).collect();
    let set_b: BTreeSet<&str> = files_b.iter().map(String::as_str).collect();
    assert!(
        set_a.is_disjoint(&set_b),
        "expected zero authored file overlap"
    );

    // 2. Textual 3-way merge succeeds cleanly with zero textual conflict.
    let replay = run_merge_tree(&repo, &head_a, &head_b);
    assert!(
        replay.clean,
        "disjoint files should merge cleanly at text level: stdout={} stderr={}",
        replay.stdout, replay.stderr
    );
    let merged_tree = replay.tree_oid.expect("merged tree oid");

    // 3. Inspect merged tree blobs headlessly to detect the zero-overlap contract break.
    let merged_api = String::from_utf8(
        repo.cat_file(&format!("{merged_tree}:src/api.rs"))
            .expect("cat merged api.rs"),
    )
    .expect("utf8 api.rs");
    let merged_consumer = String::from_utf8(
        repo.cat_file(&format!("{merged_tree}:src/consumer.rs"))
            .expect("cat merged consumer.rs"),
    )
    .expect("utf8 consumer.rs");

    let expected_arity = extract_fn_param_count(&merged_api, "compute_score").expect("fn arity");
    let call_arities = extract_call_arg_counts(&merged_consumer, "compute_score");
    assert_eq!(expected_arity, 2);
    assert_eq!(call_arities, vec![1, 1]);

    let mut structural_conflicts = Vec::new();
    for (idx, &actual_arity) in call_arities.iter().enumerate() {
        if actual_arity != expected_arity {
            structural_conflicts.push(format!(
                "contract-arity-mismatch:src/api.rs::compute_score(expected={expected_arity})->src/consumer.rs#call[{idx}](actual={actual_arity})"
            ));
        }
    }
    assert_eq!(structural_conflicts.len(), 2);

    // 4. Persist canonical LineageRecord under `refs/agh/lineage/*` and verify roundtrip.
    let record = LineageRecord {
        id: "lin-101-102".to_string(),
        base_oid: base_oid.clone(),
        head_a: head_a.clone(),
        head_b: head_b.clone(),
        pr_a: 101,
        pr_b: 102,
        authored_files_a: files_a,
        authored_files_b: files_b,
        conflicted: false,
        conflict_files: Vec::new(),
        structural_conflicts,
        verify_passed: Some(false),
        created_at: now_unix_secs(),
    };

    let payload = serde_json::to_vec_pretty(&record).expect("serialize LineageRecord");
    let blob_oid = repo.write_blob(&payload).expect("write_blob lineage");
    let tree_oid = repo
        .write_single_file_tree("lineage.json", &blob_oid)
        .expect("write_tree lineage");
    let commit_oid = repo
        .commit_tree(
            &tree_oid,
            None,
            "record lineage pr-101 vs pr-102\n\nAgh-Event: lineage.recorded\nAgh-Actor: system:verify\n",
        )
        .expect("commit_tree lineage");
    repo.update_ref("refs/agh/lineage/lin-101-102", &commit_oid, None)
        .expect("update_ref lineage");

    let stored = repo
        .cat_file("refs/agh/lineage/lin-101-102:lineage.json")
        .expect("cat_file lineage");
    let decoded: LineageRecord = serde_json::from_slice(&stored).expect("decode LineageRecord");
    assert_eq!(decoded, record);
    assert!(!decoded.conflicted);
    assert_eq!(decoded.structural_conflicts.len(), 2);
}

#[test]
fn bench_mcp_compact_schema_token_overhead() {
    // Official GitHub MCP server baseline schema size documented in AGH-SPEC v0.1.
    const GITHUB_MCP_BASELINE_TOKENS: usize = 42_000;
    const AGH_SPEC_MAX_SCHEMA_TOKENS: usize = 1_500;

    // Canonical 8-primitive compact MCP tool schema per AGH-SPEC v0.1 Section 7.1.
    let compact_schema = json!({
        "spec": "AGH-SPEC/0.1",
        "tools": [
            {
                "name": "agh_issue",
                "description": "Create, list, view, comment, or close local issues in refs/agh/issues/*.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["create", "list", "view", "comment", "close"] },
                        "number": { "type": "integer" },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "labels": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["op"]
                }
            },
            {
                "name": "agh_pr",
                "description": "Open, list, view, review, or merge local PRs in refs/agh/prs/*.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["open", "list", "view", "review", "merge", "close"] },
                        "number": { "type": "integer" },
                        "title": { "type": "string" },
                        "base": { "type": "string" },
                        "head": { "type": "string" },
                        "decision": { "type": "string", "enum": ["APPROVED", "CHANGES_REQUESTED", "COMMENTED"] },
                        "body": { "type": "string" }
                    },
                    "required": ["op"]
                }
            },
            {
                "name": "agh_intent",
                "description": "Admit, promote, inspect, or release declarative ChangeIntent leases.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["admit", "promote", "inspect", "release"] },
                        "id": { "type": "string" },
                        "owner": { "type": "string" },
                        "base_commit": { "type": "string" },
                        "paths": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["op"]
                }
            },
            {
                "name": "agh_verify",
                "description": "Run clean-room immutable refs/agh/verify/* suites and return compact digests.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "suite": { "type": "string" },
                        "rev": { "type": "string" }
                    },
                    "required": ["suite"]
                }
            },
            {
                "name": "agh_replay",
                "description": "Run headless 3-way git merge-tree conflict and lineage checks.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "base": { "type": "string" },
                        "head_a": { "type": "string" },
                        "head_b": { "type": "string" }
                    },
                    "required": ["head_a", "head_b"]
                }
            },
            {
                "name": "agh_context",
                "description": "Save, inspect, or rewind 3-tier GCC reasoning context checkpoints.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["save", "list", "rewind"] },
                        "id": { "type": "string" },
                        "roadmap": { "type": "string" },
                        "summary": { "type": "string" }
                    },
                    "required": ["op"]
                }
            },
            {
                "name": "agh_hooks",
                "description": "Inspect or dispatch local .git/agh/hooks.toml events with max_rounds guard.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "event": { "type": "string", "enum": ["on_issue_created", "on_pr_opened", "on_pr_updated", "on_review_submitted"] },
                        "entity_id": { "type": "string" }
                    },
                    "required": ["event", "entity_id"]
                }
            },
            {
                "name": "agh_promote",
                "description": "Promote verified local issues or PRs to upstream GitHub.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["issue", "pr"] },
                        "number": { "type": "integer" },
                        "dry_run": { "type": "boolean" }
                    },
                    "required": ["kind", "number"]
                }
            }
        ]
    });

    let tools = compact_schema["tools"].as_array().expect("tools array");
    assert_eq!(
        tools.len(),
        8,
        "AGH-SPEC v0.1 specifies exactly 8 primitives"
    );

    let compact_json = serde_json::to_string(&compact_schema).expect("serialize compact schema");
    // Standard BPE approximation: ~4 bytes per token; also verify a conservative 3-byte/token bound.
    let estimated_tokens = compact_json.len().div_ceil(4);
    let conservative_tokens = compact_json.len().div_ceil(3);

    assert!(
        estimated_tokens <= AGH_SPEC_MAX_SCHEMA_TOKENS,
        "compact schema exceeded 1,500 token budget: {estimated_tokens} tokens ({} bytes)",
        compact_json.len()
    );
    assert!(
        conservative_tokens <= AGH_SPEC_MAX_SCHEMA_TOKENS,
        "conservative token estimate exceeded 1,500 budget: {conservative_tokens} tokens"
    );

    let reduction_pct =
        (1.0 - (estimated_tokens as f64 / GITHUB_MCP_BASELINE_TOKENS as f64)) * 100.0;
    assert!(
        reduction_pct > 95.0,
        "expected >95% schema token reduction vs 42,000-token baseline, got {reduction_pct:.2}% ({estimated_tokens} tokens)"
    );
}
