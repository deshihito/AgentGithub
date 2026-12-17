//! ContextSniper-style compact output formatter and unresolved hunk extractor.
//!
//! Minimizes LLM context window consumption during PR inspection and review loops by:
//! - Collapsing resolved review threads and comments into a single counter.
//! - Omitting noisy generated/lockfile diffs while preserving addition/deletion stats.
//! - Extracting only minimal `+/-` context hunks around unresolved inline review comments.
//! - Supporting on-demand full expansion via `CompactConfig::expand_files`.

use crate::Result;
use crate::types::{Comment, PrState, PullRequest, ReviewDecision};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Default glob patterns for noisy generated files and lockfiles omitted from compact diffs.
pub const DEFAULT_IGNORED_PATTERNS: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Gemfile.lock",
    "composer.lock",
    "go.sum",
    "*.min.js",
    "*.min.css",
    "*.snap",
    "*.pb.go",
    "*.generated.*",
    "*.map",
];

/// Configuration controlling ContextSniper-style compact evidence extraction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactConfig {
    /// Number of context lines to include before and after an unresolved inline comment line.
    pub context_lines: usize,
    /// Maximum number of diff lines emitted per file when not explicitly expanded (`0` = unlimited).
    pub max_lines_per_file: usize,
    /// Glob patterns (supporting `*` and `?`) for files omitted from diffs by default.
    pub ignored_patterns: Vec<String>,
    /// File paths explicitly requested for full on-demand expansion (overrides `ignored_patterns`
    /// and `max_lines_per_file`).
    pub expand_files: Vec<String>,
    /// Maximum number of characters retained from the PR body (`0` = unlimited).
    pub max_body_chars: usize,
}

impl Default for CompactConfig {
    fn default() -> Self {
        Self {
            context_lines: 3,
            max_lines_per_file: 60,
            ignored_patterns: DEFAULT_IGNORED_PATTERNS
                .iter()
                .map(|p| (*p).to_string())
                .collect(),
            expand_files: Vec::new(),
            max_body_chars: 400,
        }
    }
}

impl CompactConfig {
    /// Returns `true` if `path` is explicitly listed in `expand_files`.
    pub fn is_expanded(&self, path: &str) -> bool {
        let norm = normalize_path(path);
        self.expand_files.iter().any(|p| normalize_path(p) == norm)
    }

    /// Returns `true` if `path` matches any `ignored_patterns` entry and is not in `expand_files`.
    pub fn is_ignored(&self, path: &str) -> bool {
        if self.is_expanded(path) {
            return false;
        }
        let norm = normalize_path(path);
        let basename = norm.rsplit('/').next().unwrap_or(norm);
        self.ignored_patterns.iter().any(|pattern| {
            let pat = normalize_path(pattern);
            if pat.contains('/') {
                glob_match(pat, norm)
            } else {
                glob_match(pat, basename) || glob_match(pat, norm)
            }
        })
    }
}

/// Compact representation of an unresolved PR or inline review comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactComment {
    pub id: u64,
    pub author: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

impl From<&Comment> for CompactComment {
    fn from(c: &Comment) -> Self {
        Self {
            id: c.id,
            author: c.author.clone(),
            body: c.body.trim().to_string(),
            path: c.path.as_deref().map(|p| normalize_path(p).to_string()),
            line: c.line,
        }
    }
}

/// Compact representation of a PR review containing only actionable/unresolved context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactReview {
    pub id: u64,
    pub author: String,
    pub decision: ReviewDecision,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_inline: Vec<CompactComment>,
}

/// A minimal diff hunk slice extracted for an evidence packet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkExcerpt {
    pub header: String,
    pub new_start: u32,
    pub new_end: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anchor_lines: Vec<u32>,
    pub lines: Vec<String>,
}

/// Per-file diff evidence included in an `EvidencePacket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEvidence {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub expanded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hunks: Vec<HunkExcerpt>,
}

/// Summary statistics for a file whose diff body was omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmittedFileStat {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
    pub reason: String,
}

/// Aggregate diff statistics across all files in the unified diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSummary {
    pub total_files: usize,
    pub included_files: usize,
    pub omitted_files: usize,
    pub total_additions: usize,
    pub total_deletions: usize,
}

/// ContextSniper-style compact PR Evidence Packet designed for minimal LLM token consumption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidencePacket {
    pub pr_number: u64,
    pub title: String,
    pub state: PrState,
    pub author: String,
    pub base_branch: String,
    pub head_branch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_peers: Vec<u64>,
    pub resolved_threads_collapsed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_comments: Vec<CompactComment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<CompactReview>,
    pub diff_summary: DiffSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_files: Vec<OmittedFileStat>,
}

impl EvidencePacket {
    /// Serializes this packet as ultra-compact minified JSON.
    pub fn to_compact_json(&self) -> Result<String> {
        render_compact_json(self)
    }

    /// Formats this packet as compact Markdown/text optimized for LLM consumption.
    pub fn render_compact_text(&self) -> String {
        render_compact_text(self)
    }
}

/// Builds a ContextSniper-style `EvidencePacket` from a `PullRequest` and its raw unified diff.
pub fn build_pr_evidence_packet(
    pr: &PullRequest,
    raw_unified_diff: &str,
    cfg: &CompactConfig,
) -> EvidencePacket {
    let mut resolved_threads_collapsed = 0usize;
    let mut unresolved_comments = Vec::new();
    let mut target_lines_by_file: BTreeMap<String, Vec<u32>> = BTreeMap::new();

    for comment in &pr.comments {
        if comment.resolved {
            resolved_threads_collapsed += 1;
            continue;
        }
        if let (Some(path), Some(line)) = (comment.path.as_deref(), comment.line) {
            target_lines_by_file
                .entry(normalize_path(path).to_string())
                .or_default()
                .push(line);
        }
        unresolved_comments.push(CompactComment::from(comment));
    }

    let mut reviews = Vec::new();
    for review in &pr.reviews {
        let mut unresolved_inline = Vec::new();
        for inline in &review.inline_comments {
            if inline.resolved {
                resolved_threads_collapsed += 1;
                continue;
            }
            if let (Some(path), Some(line)) = (inline.path.as_deref(), inline.line) {
                target_lines_by_file
                    .entry(normalize_path(path).to_string())
                    .or_default()
                    .push(line);
            }
            unresolved_inline.push(CompactComment::from(inline));
        }

        let trimmed_body = review.body.trim();
        let keep_review = !unresolved_inline.is_empty()
            || !trimmed_body.is_empty()
            || review.decision != ReviewDecision::Commented;

        if keep_review {
            reviews.push(CompactReview {
                id: review.id,
                author: review.author.clone(),
                decision: review.decision,
                body: trimmed_body.to_string(),
                unresolved_inline,
            });
        }
    }

    for lines in target_lines_by_file.values_mut() {
        lines.sort_unstable();
        lines.dedup();
    }

    let parsed_files = parse_unified_diff(raw_unified_diff);
    let mut files = Vec::new();
    let mut omitted_files = Vec::new();
    let mut total_additions = 0usize;
    let mut total_deletions = 0usize;

    for parsed in parsed_files {
        total_additions += parsed.additions;
        total_deletions += parsed.deletions;

        let is_expanded = cfg.is_expanded(&parsed.path);
        if parsed.is_binary && !is_expanded {
            omitted_files.push(OmittedFileStat {
                path: parsed.path,
                additions: parsed.additions,
                deletions: parsed.deletions,
                reason: "binary".to_string(),
            });
            continue;
        }

        if cfg.is_ignored(&parsed.path) {
            omitted_files.push(OmittedFileStat {
                path: parsed.path,
                additions: parsed.additions,
                deletions: parsed.deletions,
                reason: "ignored_pattern".to_string(),
            });
            continue;
        }

        if is_expanded {
            let hunks = parsed.hunks.into_iter().map(hunk_to_full_excerpt).collect();
            files.push(FileEvidence {
                path: parsed.path,
                additions: parsed.additions,
                deletions: parsed.deletions,
                truncated: false,
                expanded: true,
                hunks,
            });
            continue;
        }

        if let Some(targets) = target_lines_by_file.get(&parsed.path) {
            let extracted = extract_targeted_hunks(&parsed.hunks, targets, cfg.context_lines);
            let (hunks, truncated) = apply_line_budget(extracted, cfg.max_lines_per_file);
            files.push(FileEvidence {
                path: parsed.path,
                additions: parsed.additions,
                deletions: parsed.deletions,
                truncated,
                expanded: false,
                hunks,
            });
        } else {
            let all_excerpts: Vec<HunkExcerpt> =
                parsed.hunks.into_iter().map(hunk_to_full_excerpt).collect();
            let (hunks, truncated) = apply_line_budget(all_excerpts, cfg.max_lines_per_file);
            files.push(FileEvidence {
                path: parsed.path,
                additions: parsed.additions,
                deletions: parsed.deletions,
                truncated,
                expanded: false,
                hunks,
            });
        }
    }

    let diff_summary = DiffSummary {
        total_files: files.len() + omitted_files.len(),
        included_files: files.len(),
        omitted_files: omitted_files.len(),
        total_additions,
        total_deletions,
    };

    EvidencePacket {
        pr_number: pr.number,
        title: pr.title.clone(),
        state: pr.state,
        author: pr.author.clone(),
        base_branch: pr.base_branch.clone(),
        head_branch: pr.head_branch.clone(),
        body_summary: truncate_body(&pr.body, cfg.max_body_chars),
        labels: pr.labels.clone(),
        conflict_peers: pr.conflict_peers.clone(),
        resolved_threads_collapsed,
        unresolved_comments,
        reviews,
        diff_summary,
        files,
        omitted_files,
    }
}

/// Serializes an `EvidencePacket` as ultra-compact minified JSON.
pub fn render_compact_json(packet: &EvidencePacket) -> Result<String> {
    Ok(serde_json::to_string(packet)?)
}

/// Formats an `EvidencePacket` as compact Markdown/text for LLM consumption.
pub fn render_compact_text(packet: &EvidencePacket) -> String {
    let mut out = String::new();

    let state_label = match packet.state {
        PrState::Open => "OPEN",
        PrState::Merged => "MERGED",
        PrState::Closed => "CLOSED",
    };

    let _ = writeln!(
        out,
        "# PR #{} [{}] {} ({} -> {}) by @{}",
        packet.pr_number,
        state_label,
        packet.title,
        packet.head_branch,
        packet.base_branch,
        packet.author
    );

    if !packet.labels.is_empty() {
        let _ = writeln!(out, "Labels: {}", packet.labels.join(", "));
    }
    if !packet.conflict_peers.is_empty() {
        let peers: Vec<String> = packet
            .conflict_peers
            .iter()
            .map(|p| format!("#{p}"))
            .collect();
        let _ = writeln!(out, "Conflicts: {}", peers.join(", "));
    }
    if packet.resolved_threads_collapsed > 0 {
        let _ = writeln!(
            out,
            "Resolved threads collapsed: {}",
            packet.resolved_threads_collapsed
        );
    }

    if !packet.body_summary.is_empty() {
        let _ = writeln!(out, "\n{}", packet.body_summary);
    }

    if !packet.unresolved_comments.is_empty() || !packet.reviews.is_empty() {
        let _ = writeln!(out, "\n## Unresolved Feedback");
        for comment in &packet.unresolved_comments {
            write_compact_comment(&mut out, comment);
        }
        for review in &packet.reviews {
            let decision = match review.decision {
                ReviewDecision::Approved => "APPROVED",
                ReviewDecision::ChangesRequested => "CHANGES_REQUESTED",
                ReviewDecision::Commented => "COMMENTED",
            };
            if !review.body.is_empty() || review.unresolved_inline.is_empty() {
                let _ = writeln!(
                    out,
                    "- Review @{} [{}]: {}",
                    review.author, decision, review.body
                );
            } else {
                let _ = writeln!(out, "- Review @{} [{}]", review.author, decision);
            }
            for inline in &review.unresolved_inline {
                write_compact_comment(&mut out, inline);
            }
        }
    }

    let _ = writeln!(
        out,
        "\n## Diff ({} files: +{} / -{}, {} shown, {} omitted)",
        packet.diff_summary.total_files,
        packet.diff_summary.total_additions,
        packet.diff_summary.total_deletions,
        packet.diff_summary.included_files,
        packet.diff_summary.omitted_files
    );

    for file in &packet.files {
        let mut flags = Vec::new();
        if file.expanded {
            flags.push("expanded");
        }
        if file.truncated {
            flags.push("truncated");
        }
        if flags.is_empty() {
            let _ = writeln!(
                out,
                "\n### {} (+{}/-{})",
                file.path, file.additions, file.deletions
            );
        } else {
            let _ = writeln!(
                out,
                "\n### {} (+{}/-{}) [{}]",
                file.path,
                file.additions,
                file.deletions,
                flags.join(", ")
            );
        }
        for hunk in &file.hunks {
            if hunk.anchor_lines.is_empty() {
                let _ = writeln!(out, "```diff\n{}", hunk.header);
            } else {
                let anchors: Vec<String> =
                    hunk.anchor_lines.iter().map(|l| format!("L{l}")).collect();
                let _ = writeln!(
                    out,
                    "```diff\n{} [anchors: {}]",
                    hunk.header,
                    anchors.join(", ")
                );
            }
            for line in &hunk.lines {
                let _ = writeln!(out, "{line}");
            }
            let _ = writeln!(out, "```");
        }
    }

    if !packet.omitted_files.is_empty() {
        let _ = writeln!(out, "\n## Omitted Files");
        for omitted in &packet.omitted_files {
            let _ = writeln!(
                out,
                "- {} (+{}/-{}, {})",
                omitted.path, omitted.additions, omitted.deletions, omitted.reason
            );
        }
    }

    out
}

fn write_compact_comment(out: &mut String, comment: &CompactComment) {
    match (&comment.path, comment.line) {
        (Some(path), Some(line)) => {
            let _ = writeln!(
                out,
                "- @{} ({}:{}): {}",
                comment.author, path, line, comment.body
            );
        }
        (Some(path), None) => {
            let _ = writeln!(out, "- @{} ({}): {}", comment.author, path, comment.body);
        }
        _ => {
            let _ = writeln!(out, "- @{}: {}", comment.author, comment.body);
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn normalize_path(path: &str) -> &str {
    let mut s = path.trim();
    if let Some(stripped) = s.strip_prefix("a/") {
        s = stripped;
    } else if let Some(stripped) = s.strip_prefix("b/") {
        s = stripped;
    }
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped;
    }
    s.trim_start_matches('/')
}

fn truncate_body(body: &str, max_chars: usize) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return trimmed.to_string();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(max_chars).collect();
    format!("{}...", prefix.trim_end())
}

/// Simple wildcard glob matcher supporting `*` (0+ chars) and `?` (single char).
fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffLineKind {
    Context,
    Added,
    Removed,
    NoNewline,
}

#[derive(Debug, Clone)]
struct ParsedDiffLine {
    kind: DiffLineKind,
    old_line: Option<u32>,
    new_line: Option<u32>,
    anchor_new_line: u32,
    raw: String,
}

#[derive(Debug, Clone)]
struct ParsedHunk {
    header: String,
    old_start: u32,
    new_start: u32,
    lines: Vec<ParsedDiffLine>,
}

#[derive(Debug, Clone)]
struct ParsedFileDiff {
    path: String,
    additions: usize,
    deletions: usize,
    is_binary: bool,
    hunks: Vec<ParsedHunk>,
}

fn parse_unified_diff(raw: &str) -> Vec<ParsedFileDiff> {
    let mut files: Vec<ParsedFileDiff> = Vec::new();
    let mut current_file: Option<ParsedFileDiff> = None;
    let mut current_hunk: Option<ParsedHunk> = None;
    let mut old_cursor: u32 = 0;
    let mut new_cursor: u32 = 0;
    let mut pending_old_path: Option<String> = None;

    let flush_hunk = |file: &mut Option<ParsedFileDiff>, hunk: &mut Option<ParsedHunk>| {
        if let (Some(f), Some(h)) = (file.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };
    let flush_file = |files: &mut Vec<ParsedFileDiff>,
                      file: &mut Option<ParsedFileDiff>,
                      hunk: &mut Option<ParsedHunk>| {
        flush_hunk(file, hunk);
        if let Some(f) = file.take() {
            files.push(f);
        }
    };

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_file(&mut files, &mut current_file, &mut current_hunk);
            pending_old_path = None;
            let path = parse_diff_git_path(rest);
            current_file = Some(ParsedFileDiff {
                path,
                additions: 0,
                deletions: 0,
                is_binary: false,
                hunks: Vec::new(),
            });
            continue;
        }

        if let Some(rest) = line.strip_prefix("--- ") {
            let p = rest.split('\t').next().unwrap_or(rest).trim();
            if current_file.is_none() {
                flush_file(&mut files, &mut current_file, &mut current_hunk);
                pending_old_path = Some(normalize_path(p).to_string());
            } else if p != "/dev/null" {
                pending_old_path = Some(normalize_path(p).to_string());
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ") {
            let p = rest.split('\t').next().unwrap_or(rest).trim();
            let resolved_path = if p == "/dev/null" {
                pending_old_path.clone().unwrap_or_default()
            } else {
                normalize_path(p).to_string()
            };
            if let Some(f) = current_file.as_mut() {
                if !resolved_path.is_empty() {
                    f.path = resolved_path;
                }
            } else {
                current_file = Some(ParsedFileDiff {
                    path: resolved_path,
                    additions: 0,
                    deletions: 0,
                    is_binary: false,
                    hunks: Vec::new(),
                });
            }
            continue;
        }

        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            if let Some(f) = current_file.as_mut() {
                f.is_binary = true;
            }
            continue;
        }

        if line.starts_with("@@ ")
            && let Some((old_start, new_start)) = parse_hunk_header(line)
        {
            flush_hunk(&mut current_file, &mut current_hunk);
            old_cursor = old_start;
            new_cursor = new_start;
            current_hunk = Some(ParsedHunk {
                header: line.to_string(),
                old_start,
                new_start,
                lines: Vec::new(),
            });
            continue;
        }

        if let (Some(f), Some(h)) = (current_file.as_mut(), current_hunk.as_mut()) {
            if line.starts_with('+') && !line.starts_with("+++") {
                f.additions += 1;
                h.lines.push(ParsedDiffLine {
                    kind: DiffLineKind::Added,
                    old_line: None,
                    new_line: Some(new_cursor),
                    anchor_new_line: new_cursor,
                    raw: line.to_string(),
                });
                new_cursor += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                f.deletions += 1;
                h.lines.push(ParsedDiffLine {
                    kind: DiffLineKind::Removed,
                    old_line: Some(old_cursor),
                    new_line: None,
                    anchor_new_line: new_cursor,
                    raw: line.to_string(),
                });
                old_cursor += 1;
            } else if line.starts_with(' ') {
                h.lines.push(ParsedDiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(old_cursor),
                    new_line: Some(new_cursor),
                    anchor_new_line: new_cursor,
                    raw: line.to_string(),
                });
                old_cursor += 1;
                new_cursor += 1;
            } else if line.starts_with('\\') {
                let prev_anchor = h
                    .lines
                    .last()
                    .map(|l| l.anchor_new_line)
                    .unwrap_or(new_cursor);
                h.lines.push(ParsedDiffLine {
                    kind: DiffLineKind::NoNewline,
                    old_line: None,
                    new_line: None,
                    anchor_new_line: prev_anchor,
                    raw: line.to_string(),
                });
            }
        }
    }

    flush_file(&mut files, &mut current_file, &mut current_hunk);
    files
}

fn parse_diff_git_path(rest: &str) -> String {
    let mut parts = rest.split_whitespace();
    let first = parts.next().unwrap_or("");
    let second = parts.next().unwrap_or(first);
    normalize_path(second).to_string()
}

fn parse_hunk_header(header: &str) -> Option<(u32, u32)> {
    let rest = header.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start: u32 = old_part.split(',').next()?.parse().ok()?;
    let new_start: u32 = new_part.split(',').next()?.parse().ok()?;
    Some((old_start, new_start))
}

fn hunk_to_full_excerpt(hunk: ParsedHunk) -> HunkExcerpt {
    let new_end = hunk
        .lines
        .iter()
        .filter_map(|l| l.new_line)
        .next_back()
        .unwrap_or(hunk.new_start);
    HunkExcerpt {
        header: hunk.header,
        new_start: hunk.new_start,
        new_end,
        anchor_lines: Vec::new(),
        lines: hunk.lines.into_iter().map(|l| l.raw).collect(),
    }
}

fn extract_targeted_hunks(
    hunks: &[ParsedHunk],
    targets: &[u32],
    context_lines: usize,
) -> Vec<HunkExcerpt> {
    let ctx = u32::try_from(context_lines).unwrap_or(u32::MAX);
    let mut excerpts = Vec::new();

    for hunk in hunks {
        if hunk.lines.is_empty() {
            continue;
        }

        let mut intervals: Vec<(usize, usize, Vec<u32>)> = Vec::new();

        for &target in targets {
            let low = target.saturating_sub(ctx);
            let high = target.saturating_add(ctx);

            let mut first_idx: Option<usize> = None;
            let mut last_idx: Option<usize> = None;

            for (idx, line) in hunk.lines.iter().enumerate() {
                if line.kind == DiffLineKind::NoNewline {
                    continue;
                }
                if line.anchor_new_line >= low && line.anchor_new_line <= high {
                    if first_idx.is_none() {
                        first_idx = Some(idx);
                    }
                    last_idx = Some(idx);
                }
            }

            if let (Some(start), Some(mut end)) = (first_idx, last_idx) {
                if end + 1 < hunk.lines.len() && hunk.lines[end + 1].kind == DiffLineKind::NoNewline
                {
                    end += 1;
                }
                intervals.push((start, end, vec![target]));
            }
        }

        if intervals.is_empty() {
            continue;
        }

        intervals.sort_by_key(|(s, e, _)| (*s, *e));
        let mut merged: Vec<(usize, usize, Vec<u32>)> = Vec::new();
        for (start, end, mut anchors) in intervals {
            if let Some(last) = merged.last_mut()
                && start <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(end);
                last.2.append(&mut anchors);
                last.2.sort_unstable();
                last.2.dedup();
                continue;
            }
            merged.push((start, end, anchors));
        }

        for (start, end, anchor_lines) in merged {
            let slice = &hunk.lines[start..=end];
            let old_start = slice
                .iter()
                .filter_map(|l| l.old_line)
                .next()
                .unwrap_or(hunk.old_start);
            let new_start = slice
                .iter()
                .filter_map(|l| l.new_line)
                .next()
                .unwrap_or(hunk.new_start);
            let new_end = slice
                .iter()
                .filter_map(|l| l.new_line)
                .next_back()
                .unwrap_or(new_start);
            let old_count = slice
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Removed))
                .count();
            let new_count = slice
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Added))
                .count();

            let header = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@");
            excerpts.push(HunkExcerpt {
                header,
                new_start,
                new_end,
                anchor_lines,
                lines: slice.iter().map(|l| l.raw.clone()).collect(),
            });
        }
    }

    excerpts
}

fn apply_line_budget(hunks: Vec<HunkExcerpt>, max_lines: usize) -> (Vec<HunkExcerpt>, bool) {
    if max_lines == 0 {
        return (hunks, false);
    }

    let mut remaining = max_lines;
    let mut out = Vec::new();
    let mut truncated = false;

    for mut hunk in hunks {
        if remaining == 0 {
            truncated = true;
            break;
        }
        if hunk.lines.len() <= remaining {
            remaining -= hunk.lines.len();
            out.push(hunk);
        } else {
            hunk.lines.truncate(remaining);
            out.push(hunk);
            truncated = true;
            remaining = 0;
        }
    }

    (out, truncated)
}
