use agh_core::compact::{
    CompactConfig, EvidencePacket, build_pr_evidence_packet, render_compact_json,
    render_compact_text,
};
use agh_core::types::{Comment, PrReview, PrState, PullRequest, ReviewDecision};
use serde_json::json;

fn sample_pr_with_reviews() -> PullRequest {
    PullRequest {
        number: 42,
        title: "Implement deterministic lockfile compaction".to_string(),
        body: "This PR introduces deterministic diff compaction and hunk extraction for agent review loops.".to_string(),
        state: PrState::Open,
        author: "agent-alpha".to_string(),
        base_branch: "main".to_string(),
        head_branch: "feat/compact".to_string(),
        base_oid: Some("1111111111111111111111111111111111111111".to_string()),
        head_oid: Some("2222222222222222222222222222222222222222".to_string()),
        worktree_path: Some("/tmp/wt-42".to_string()),
        linked_issue: Some(11),
        labels: vec!["phase-2".to_string(), "performance".to_string()],
        reviews: vec![
            PrReview {
                id: 101,
                author: "reviewer-bot".to_string(),
                decision: ReviewDecision::Commented,
                body: String::new(),
                created_at: 1_700_000_100,
                inline_comments: vec![
                    Comment {
                        id: 201,
                        author: "reviewer-bot".to_string(),
                        body: "Nit: rename variable `x` to `count`.".to_string(),
                        created_at: 1_700_000_101,
                        path: Some("src/engine.rs".to_string()),
                        line: Some(5),
                        resolved: true,
                    },
                    Comment {
                        id: 202,
                        author: "reviewer-bot".to_string(),
                        body: "Add doc comment on public struct.".to_string(),
                        created_at: 1_700_000_102,
                        path: Some("src/engine.rs".to_string()),
                        line: Some(8),
                        resolved: true,
                    },
                ],
            },
            PrReview {
                id: 102,
                author: "lead-dev".to_string(),
                decision: ReviewDecision::ChangesRequested,
                body: "Please handle empty input before indexing.".to_string(),
                created_at: 1_700_000_200,
                inline_comments: vec![
                    Comment {
                        id: 203,
                        author: "lead-dev".to_string(),
                        body: "Avoid unwrap here; return Result instead.".to_string(),
                        created_at: 1_700_000_201,
                        path: Some("src/engine.rs".to_string()),
                        line: Some(55),
                        resolved: false,
                    },
                    Comment {
                        id: 204,
                        author: "lead-dev".to_string(),
                        body: "Already fixed in latest push.".to_string(),
                        created_at: 1_700_000_202,
                        path: Some("src/engine.rs".to_string()),
                        line: Some(12),
                        resolved: true,
                    },
                ],
            },
        ],
        comments: vec![
            Comment {
                id: 301,
                author: "ci-bot".to_string(),
                body: "Initial lint check failed (fixed).".to_string(),
                created_at: 1_700_000_050,
                path: None,
                line: None,
                resolved: true,
            },
            Comment {
                id: 302,
                author: "maintainer".to_string(),
                body: "Keep backward compatibility with JSON output.".to_string(),
                created_at: 1_700_000_300,
                path: None,
                line: None,
                resolved: false,
            },
        ],
        conflict_peers: vec![],
        created_at: 1_700_000_000,
        updated_at: 1_700_000_300,
    }
}

fn build_large_engine_diff() -> String {
    let mut diff = String::new();
    diff.push_str("diff --git a/src/engine.rs b/src/engine.rs\n");
    diff.push_str("index 1111111..2222222 100644\n");
    diff.push_str("--- a/src/engine.rs\n");
    diff.push_str("+++ b/src/engine.rs\n");
    // Hunk 1: lines 1..20 (no unresolved comments — should be dropped)
    diff.push_str("@@ -1,10 +1,12 @@\n");
    for i in 1..=10 {
        diff.push_str(&format!(" fn helper_{i}() {{}}\n"));
    }
    diff.push_str("+fn added_helper_11() {}\n");
    diff.push_str("+fn added_helper_12() {}\n");

    // Hunk 2: lines 40..75 (unresolved comment at line 55)
    diff.push_str("@@ -40,30 +42,32 @@\n");
    for line_no in 42..=73 {
        if line_no == 55 {
            diff.push_str("-    let val = items.first().unwrap();\n");
            diff.push_str("+    let val = items.first().expect(\"non-empty\");\n");
        } else if line_no == 60 {
            diff.push_str("+    log_step(val);\n");
        } else {
            diff.push_str(&format!("    let step_{line_no} = {line_no};\n"));
        }
    }

    // Lockfile diff: Cargo.lock (should be omitted by default)
    diff.push_str("diff --git a/Cargo.lock b/Cargo.lock\n");
    diff.push_str("index 3333333..4444444 100644\n");
    diff.push_str("--- a/Cargo.lock\n");
    diff.push_str("+++ b/Cargo.lock\n");
    diff.push_str("@@ -1,4 +1,44 @@\n");
    diff.push_str(" # This file is automatically @generated by Cargo.\n");
    diff.push_str("-version = 3\n");
    diff.push_str("+version = 4\n");
    for i in 0..40 {
        diff.push_str(&format!("+name = \"dep-{i}\"\n"));
    }

    // Generated minified JS & snapshot diffs (should be omitted by default)
    diff.push_str("diff --git a/web/dist/app.min.js b/web/dist/app.min.js\n");
    diff.push_str("--- a/web/dist/app.min.js\n");
    diff.push_str("+++ b/web/dist/app.min.js\n");
    diff.push_str("@@ -1,1 +1,2 @@\n");
    diff.push_str("-!function(){console.log('old')}()\n");
    diff.push_str("+!function(){console.log('new')}()\n");
    diff.push_str("+!function(){console.log('extra')}()\n");

    diff.push_str("diff --git a/tests/snapshots/ui.snap b/tests/snapshots/ui.snap\n");
    diff.push_str("--- a/tests/snapshots/ui.snap\n");
    diff.push_str("+++ b/tests/snapshots/ui.snap\n");
    diff.push_str("@@ -1,2 +1,3 @@\n");
    diff.push_str(" ---\n");
    diff.push_str("-old snapshot\n");
    diff.push_str("+new snapshot\n");
    diff.push_str("+extra line\n");

    diff
}

#[test]
fn collapses_resolved_threads_and_keeps_unresolved() {
    let pr = sample_pr_with_reviews();
    let diff = build_large_engine_diff();
    let cfg = CompactConfig::default();

    let packet = build_pr_evidence_packet(&pr, &diff, &cfg);

    // 2 resolved inline in review 101 + 1 resolved inline in review 102 + 1 resolved PR comment = 4
    assert_eq!(packet.resolved_threads_collapsed, 4);

    // Review 101 had only resolved comments and empty body + Commented decision -> collapsed away
    assert_eq!(packet.reviews.len(), 1);
    assert_eq!(packet.reviews[0].id, 102);
    assert_eq!(packet.reviews[0].unresolved_inline.len(), 1);
    assert_eq!(packet.reviews[0].unresolved_inline[0].id, 203);
    assert_eq!(packet.reviews[0].unresolved_inline[0].line, Some(55));

    // Only unresolved top-level PR comment remains
    assert_eq!(packet.unresolved_comments.len(), 1);
    assert_eq!(packet.unresolved_comments[0].id, 302);
}

#[test]
fn omits_lockfiles_and_generated_files_but_allows_expand_files() {
    let pr = sample_pr_with_reviews();
    let diff = build_large_engine_diff();

    // Default config omits Cargo.lock, app.min.js, ui.snap
    let default_packet = build_pr_evidence_packet(&pr, &diff, &CompactConfig::default());
    assert_eq!(default_packet.files.len(), 1);
    assert_eq!(default_packet.files[0].path, "src/engine.rs");
    assert_eq!(default_packet.omitted_files.len(), 3);

    let cargo_lock = default_packet
        .omitted_files
        .iter()
        .find(|f| f.path == "Cargo.lock")
        .expect("Cargo.lock should be in omitted_files");
    assert_eq!(cargo_lock.additions, 41);
    assert_eq!(cargo_lock.deletions, 1);
    assert_eq!(cargo_lock.reason, "ignored_pattern");

    // Explicit expand_files overrides ignored_patterns for Cargo.lock
    let expanded_cfg = CompactConfig {
        expand_files: vec!["Cargo.lock".to_string()],
        ..CompactConfig::default()
    };
    let expanded_packet = build_pr_evidence_packet(&pr, &diff, &expanded_cfg);
    assert!(
        expanded_packet
            .omitted_files
            .iter()
            .all(|f| f.path != "Cargo.lock"),
        "Cargo.lock should not be omitted when listed in expand_files"
    );
    let expanded_lock = expanded_packet
        .files
        .iter()
        .find(|f| f.path == "Cargo.lock")
        .expect("Cargo.lock should appear in files when expanded");
    assert!(expanded_lock.expanded);
    assert!(!expanded_lock.truncated);
    assert_eq!(expanded_lock.additions, 41);
    assert_eq!(expanded_lock.deletions, 1);
    assert!(!expanded_lock.hunks.is_empty());
    assert!(
        expanded_lock.hunks[0].lines.len() >= 40,
        "expanded Cargo.lock should retain its full diff lines"
    );
}

#[test]
fn extracts_targeted_hunks_around_inline_review_lines() {
    let pr = sample_pr_with_reviews();
    let diff = build_large_engine_diff();
    let cfg = CompactConfig {
        context_lines: 2,
        ..CompactConfig::default()
    };

    let packet = build_pr_evidence_packet(&pr, &diff, &cfg);
    let engine = packet
        .files
        .iter()
        .find(|f| f.path == "src/engine.rs")
        .expect("src/engine.rs should be included");

    // Only 1 targeted excerpt around line 55; unrelated hunk 1 (lines 1..12) is dropped
    assert_eq!(engine.hunks.len(), 1);
    let excerpt = &engine.hunks[0];
    assert_eq!(excerpt.anchor_lines, vec![55]);
    assert!(excerpt.new_start >= 53 && excerpt.new_start <= 55);
    assert!(excerpt.new_end >= 55 && excerpt.new_end <= 57);
    assert!(
        excerpt
            .lines
            .iter()
            .any(|l| l.contains("items.first().expect")),
        "targeted hunk must include the commented line 55"
    );
    assert!(
        excerpt
            .lines
            .iter()
            .any(|l| l.contains("items.first().unwrap")),
        "targeted hunk should preserve adjacent removed line at line 55"
    );
    assert!(
        !excerpt.lines.iter().any(|l| l.contains("step_42")),
        "distant context lines outside +/- context_lines must be excluded"
    );
    assert!(
        !excerpt.lines.iter().any(|l| l.contains("helper_1")),
        "unrelated hunks must be excluded"
    );

    // Compact JSON round-trip and compact text output sanity
    let compact_json = render_compact_json(&packet).expect("compact json");
    let decoded: EvidencePacket = serde_json::from_str(&compact_json).expect("roundtrip decode");
    assert_eq!(decoded, packet);

    let compact_text = render_compact_text(&packet);
    assert!(compact_text.contains("# PR #42 [OPEN]"));
    assert!(compact_text.contains("Resolved threads collapsed: 4"));
    assert!(compact_text.contains("[anchors: L55]"));
    assert!(compact_text.contains("Cargo.lock (+41/-1, ignored_pattern)"));
}

#[test]
fn achieves_at_least_70_percent_byte_and_token_reduction_vs_verbose_github_rest_payload() {
    // Construct a realistic GitHub REST-style PR review roundtrip payload:
    // - Full PR metadata + 15 resolved review threads + 2 unresolved inline comments
    // - Full unified diff across source files + large Cargo.lock + package-lock.json + snapshot
    let mut reviews = Vec::new();
    let mut verbose_rest_threads = Vec::new();

    for i in 1..=15u64 {
        let resolved_comment = Comment {
            id: 1000 + i,
            author: format!("reviewer-{i}"),
            body: format!(
                "Resolved review thread #{i}: Please verify edge-case handling, naming conventions, and error propagation across module boundary {i}. Fixed in subsequent commit."
            ),
            created_at: 1_700_000_000 + i * 10,
            path: Some("src/processor.rs".to_string()),
            line: Some(10 + (i as u32) * 3),
            resolved: true,
        };
        reviews.push(PrReview {
            id: 500 + i,
            author: format!("reviewer-{i}"),
            decision: ReviewDecision::Commented,
            body: String::new(),
            created_at: 1_700_000_000 + i * 10,
            inline_comments: vec![resolved_comment.clone()],
        });

        verbose_rest_threads.push(json!({
            "id": resolved_comment.id,
            "node_id": format!("PRRC_kwDOExample{i}"),
            "pull_request_review_id": 500 + i,
            "diff_hunk": "@@ -10,12 +10,14 @@ pub fn process_batch(input: &[u8]) -> Result<Vec<u8>> {\n     let mut buf = Vec::with_capacity(input.len());\n+    buf.extend_from_slice(input);\n     Ok(buf)",
            "path": "src/processor.rs",
            "position": 10 + i * 3,
            "original_position": 10 + i * 3,
            "commit_id": "2222222222222222222222222222222222222222",
            "original_commit_id": "1111111111111111111111111111111111111111",
            "user": {
                "login": format!("reviewer-{i}"),
                "id": 9000 + i,
                "avatar_url": format!("https://avatars.githubusercontent.com/u/{}?v=4", 9000 + i),
                "html_url": format!("https://github.com/reviewer-{i}"),
                "type": "User",
                "site_admin": false
            },
            "body": resolved_comment.body,
            "created_at": "2026-12-16T10:00:00Z",
            "updated_at": "2026-12-16T10:05:00Z",
            "html_url": format!("https://github.com/deshihito/AgentGithub/pull/99#discussion_r{}", 1000 + i),
            "resolved": true
        }));
    }

    // Add 1 active review with 2 unresolved inline comments
    let unresolved_1 = Comment {
        id: 2001,
        author: "security-reviewer".to_string(),
        body: "Bounds check slice index before decoding header.".to_string(),
        created_at: 1_700_000_900,
        path: Some("src/processor.rs".to_string()),
        line: Some(120),
        resolved: false,
    };
    let unresolved_2 = Comment {
        id: 2002,
        author: "security-reviewer".to_string(),
        body: "Use checked_add to prevent integer overflow.".to_string(),
        created_at: 1_700_000_901,
        path: Some("src/processor.rs".to_string()),
        line: Some(210),
        resolved: false,
    };
    reviews.push(PrReview {
        id: 600,
        author: "security-reviewer".to_string(),
        decision: ReviewDecision::ChangesRequested,
        body: "Two safety checks remaining.".to_string(),
        created_at: 1_700_000_900,
        inline_comments: vec![unresolved_1.clone(), unresolved_2.clone()],
    });

    let pr = PullRequest {
        number: 99,
        title: "Optimize streaming diff processor".to_string(),
        body: "Implements zero-copy streaming diff processor with bounded memory usage and lockfile filters.".to_string(),
        state: PrState::Open,
        author: "agent-worker".to_string(),
        base_branch: "main".to_string(),
        head_branch: "feat/streaming-diff".to_string(),
        base_oid: Some("1111111111111111111111111111111111111111".to_string()),
        head_oid: Some("2222222222222222222222222222222222222222".to_string()),
        worktree_path: None,
        linked_issue: Some(11),
        labels: vec!["phase-2".to_string()],
        reviews,
        comments: Vec::new(),
        conflict_peers: Vec::new(),
        created_at: 1_700_000_000,
        updated_at: 1_700_000_901,
    };

    // Build realistic multi-file unified diff
    let mut full_diff = String::new();
    full_diff.push_str("diff --git a/src/processor.rs b/src/processor.rs\n");
    full_diff.push_str("--- a/src/processor.rs\n");
    full_diff.push_str("+++ b/src/processor.rs\n");
    // Large hunk 1: lines 1..240
    full_diff.push_str("@@ -1,235 +1,240 @@\n");
    for line_no in 1..=240 {
        if line_no == 120 {
            full_diff.push_str("+    let header = &buf[0..16]; // unchecked\n");
        } else if line_no == 210 {
            full_diff.push_str("+    let next_offset = offset + chunk_len;\n");
        } else if line_no % 40 == 0 {
            full_diff.push_str(&format!(
                "+    let metric_{line_no} = record_metric({line_no});\n"
            ));
        } else {
            full_diff.push_str(&format!(
                "    let unchanged_context_line_{line_no} = compute_value({line_no});\n"
            ));
        }
    }

    // Large Cargo.lock diff
    full_diff.push_str("diff --git a/Cargo.lock b/Cargo.lock\n");
    full_diff.push_str("--- a/Cargo.lock\n");
    full_diff.push_str("+++ b/Cargo.lock\n");
    full_diff.push_str("@@ -1,10 +1,210 @@\n");
    for i in 0..200 {
        full_diff.push_str(&format!(
            "+[[package]] name = \"crate-{i}\" version = \"1.0.{i}\" checksum = \"deadbeef{i:08x}\"\n"
        ));
    }

    // Large package-lock.json diff
    full_diff.push_str("diff --git a/web/package-lock.json b/web/package-lock.json\n");
    full_diff.push_str("--- a/web/package-lock.json\n");
    full_diff.push_str("+++ b/web/package-lock.json\n");
    full_diff.push_str("@@ -1,5 +1,155 @@\n");
    for i in 0..150 {
        full_diff.push_str(&format!(
            "+    \"node_modules/pkg-{i}\": {{ \"version\": \"2.{i}.0\", \"integrity\": \"sha512-abcdef{i}\" }},\n"
        ));
    }

    // Verbose GitHub REST-style JSON payload combining PR, full diff, and review threads
    let verbose_rest_payload = serde_json::to_string_pretty(&json!({
        "url": "https://api.github.com/repos/deshihito/AgentGithub/pulls/99",
        "id": 999_000_099,
        "node_id": "PR_kwDOExample99",
        "html_url": "https://github.com/deshihito/AgentGithub/pull/99",
        "diff_url": "https://github.com/deshihito/AgentGithub/pull/99.diff",
        "patch_url": "https://github.com/deshihito/AgentGithub/pull/99.patch",
        "number": pr.number,
        "state": "open",
        "locked": false,
        "title": pr.title,
        "user": {
            "login": pr.author,
            "id": 12345,
            "avatar_url": "https://avatars.githubusercontent.com/u/12345?v=4",
            "html_url": "https://github.com/agent-worker",
            "type": "Bot"
        },
        "body": pr.body,
        "head": { "ref": pr.head_branch, "sha": pr.head_oid },
        "base": { "ref": pr.base_branch, "sha": pr.base_oid },
        "review_comments": verbose_rest_threads,
        "raw_diff": full_diff
    }))
    .expect("serialize verbose payload");

    let cfg = CompactConfig::default();
    let packet = build_pr_evidence_packet(&pr, &full_diff, &cfg);
    let compact_json = packet.to_compact_json().expect("compact json");
    let compact_text = packet.render_compact_text();

    let verbose_bytes = verbose_rest_payload.len();
    let compact_json_bytes = compact_json.len();
    let compact_text_bytes = compact_text.len();

    let json_byte_reduction = 1.0 - (compact_json_bytes as f64 / verbose_bytes as f64);
    let text_byte_reduction = 1.0 - (compact_text_bytes as f64 / verbose_bytes as f64);

    // Approximate token count (whitespace/punctuation chunks; closely tracks BPE token ratio)
    let approx_tokens = |s: &str| -> usize {
        s.split(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '{' | '}' | '[' | ']' | '"'))
            .filter(|tok| !tok.is_empty())
            .count()
    };
    let verbose_tokens = approx_tokens(&verbose_rest_payload);
    let compact_json_tokens = approx_tokens(&compact_json);
    let compact_text_tokens = approx_tokens(&compact_text);

    let json_token_reduction = 1.0 - (compact_json_tokens as f64 / verbose_tokens as f64);
    let text_token_reduction = 1.0 - (compact_text_tokens as f64 / verbose_tokens as f64);

    assert_eq!(packet.resolved_threads_collapsed, 15);
    assert_eq!(packet.omitted_files.len(), 2);
    assert_eq!(packet.files.len(), 1);
    assert_eq!(packet.files[0].hunks.len(), 2);

    assert!(
        json_byte_reduction >= 0.70,
        "expected >= 70% JSON byte reduction, got {:.2}% ({compact_json_bytes} vs {verbose_bytes})",
        json_byte_reduction * 100.0
    );
    assert!(
        text_byte_reduction >= 0.70,
        "expected >= 70% text byte reduction, got {:.2}% ({compact_text_bytes} vs {verbose_bytes})",
        text_byte_reduction * 100.0
    );
    assert!(
        json_token_reduction >= 0.70,
        "expected >= 70% JSON token reduction, got {:.2}% ({compact_json_tokens} vs {verbose_tokens})",
        json_token_reduction * 100.0
    );
    assert!(
        text_token_reduction >= 0.70,
        "expected >= 70% text token reduction, got {:.2}% ({compact_text_tokens} vs {verbose_tokens})",
        text_token_reduction * 100.0
    );
}
