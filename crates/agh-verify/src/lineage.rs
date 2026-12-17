//! 3-way conflict & verification lineage graph store (`refs/agh/lineage/*`) and
//! MERGEGYM-inspired (arXiv:2610.04779) open-time conflict risk predictor + queue planner
//! (`agh plan-queue`) — Phase 4-3 (#20).

use agh_core::error::{AghError, Result};
use agh_core::git_exec::GitRepo;
use agh_core::types::LineageRecord;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

const LINEAGE_REF_PREFIX: &str = "refs/agh/lineage/";
const LINEAGE_BLOB_NAME: &str = "lineage.json";

/// Git-native store persisting [`LineageRecord`] entries under `refs/agh/lineage/<id>`.
#[derive(Debug, Clone)]
pub struct LineageStore {
    repo: GitRepo,
}

impl LineageStore {
    /// Create a new [`LineageStore`] backed by `repo`.
    pub fn new(repo: &GitRepo) -> Self {
        Self { repo: repo.clone() }
    }

    /// Persist a [`LineageRecord`] under `refs/agh/lineage/<id>` as a Git commit
    /// without touching `HEAD` or the working tree. Returns the created commit OID.
    pub fn record(&self, record: &LineageRecord) -> Result<String> {
        validate_record_id(&record.id)?;
        let ref_name = format!("{LINEAGE_REF_PREFIX}{}", record.id);
        let parent_oid = self.repo.rev_parse_opt(&ref_name);
        let payload = serde_json::to_vec_pretty(record)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self
            .repo
            .write_single_file_tree(LINEAGE_BLOB_NAME, &blob_oid)?;
        let commit_msg = format!(
            "agh lineage {}: pr #{} x pr #{} (conflicted={})\n\nAgh-Entity: lineage\nAgh-Id: {}\n",
            record.id, record.pr_a, record.pr_b, record.conflicted, record.id
        );
        let commit_oid = self
            .repo
            .commit_tree(&tree_oid, parent_oid.as_deref(), &commit_msg)?;
        self.repo
            .update_ref(&ref_name, &commit_oid, parent_oid.as_deref())?;
        Ok(commit_oid)
    }

    /// Load a single [`LineageRecord`] by its `id`.
    pub fn get(&self, id: &str) -> Result<LineageRecord> {
        validate_record_id(id)?;
        let ref_name = format!("{LINEAGE_REF_PREFIX}{id}");
        if self.repo.rev_parse_opt(&ref_name).is_none() {
            return Err(AghError::NotFound {
                kind: "lineage".to_string(),
                id: id.to_string(),
            });
        }
        let bytes = read_json_blob_from_ref(
            &self.repo,
            &ref_name,
            &[LINEAGE_BLOB_NAME, "record.json", "event.json"],
        )?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Load all [`LineageRecord`] entries stored under `refs/agh/lineage/*`,
    /// sorted deterministically by `(created_at, id)`.
    pub fn list(&self) -> Result<Vec<LineageRecord>> {
        let refs = self.repo.list_refs(LINEAGE_REF_PREFIX)?;
        let mut records = Vec::with_capacity(refs.len());
        for (ref_name, _oid) in refs {
            if let Some(id) = ref_name.strip_prefix(LINEAGE_REF_PREFIX) {
                records.push(self.get(id)?);
            }
        }
        records.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(records)
    }

    /// Export all stored [`LineageRecord`] entries as newline-delimited JSON (JSONL).
    pub fn export_jsonl(&self) -> Result<String> {
        let mut buf = Vec::new();
        self.export_jsonl_to_writer(&mut buf)?;
        String::from_utf8(buf).map_err(|e| AghError::Storage(format!("invalid utf-8 jsonl: {e}")))
    }

    /// Stream all stored [`LineageRecord`] entries as JSONL into `writer`,
    /// returning the number of records exported.
    pub fn export_jsonl_to_writer<W: Write>(&self, writer: &mut W) -> Result<usize> {
        let records = self.list()?;
        for record in &records {
            let line = serde_json::to_string(record)?;
            writeln!(writer, "{line}")?;
        }
        Ok(records.len())
    }
}

fn validate_record_id(id: &str) -> Result<()> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed != id
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(AghError::InvalidArgument(format!(
            "invalid lineage record id: '{id}'"
        )));
    }
    Ok(())
}

fn read_json_blob_from_ref(repo: &GitRepo, ref_name: &str, candidates: &[&str]) -> Result<Vec<u8>> {
    let mut last_err = None;
    for candidate in candidates {
        let spec = format!("{ref_name}:{candidate}");
        match repo.cat_file(&spec) {
            Ok(bytes) => return Ok(bytes),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err
        .unwrap_or_else(|| AghError::Storage(format!("no JSON payload found in ref {ref_name}"))))
}

/// Candidate task considered for parallel or sequential scheduling by [`plan_execution_queue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateTask {
    pub id: String,
    pub title: String,
    /// Files directly authored/modified by this task.
    #[serde(default)]
    pub target_files: Vec<String>,
    /// Additional files inherited from branch/task lineage (MERGEGYM Lineage-Union rule).
    #[serde(default)]
    pub lineage_files: Vec<String>,
    /// Optional scheduling priority (higher values are scheduled earlier on ties).
    #[serde(default)]
    pub priority: i32,
}

impl CandidateTask {
    /// Returns the deduplicated union of `target_files` and `lineage_files`.
    pub fn lineage_union_files(&self) -> BTreeSet<String> {
        self.target_files
            .iter()
            .chain(self.lineage_files.iter())
            .map(|p| normalize_path(p))
            .filter(|p| !p.is_empty())
            .collect()
    }
}

/// Open-time conflict risk breakdown for a pair of candidate tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskScore {
    /// Combined open-time conflict probability/risk in `0.0..=1.0`.
    pub score: f64,
    /// Lineage-union overlap component in `0.0..=1.0`.
    pub lineage_union_overlap: f64,
    /// File-hotspot conflict rate component across overlapping files in `0.0..=1.0`.
    pub hotspot_score: f64,
    /// Historical co-occurrence conflict prior across file pairs in `0.0..=1.0`.
    pub cooccurrence_prior: f64,
    /// Sorted files present in both tasks' lineage-union file sets.
    pub overlapping_files: Vec<String>,
    /// Human-readable explanations of the active risk factors.
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default)]
struct ConflictStats {
    exposures: u64,
    conflicts: u64,
}

impl ConflictStats {
    fn rate(self) -> f64 {
        if self.exposures == 0 {
            0.0
        } else {
            (self.conflicts as f64 / self.exposures as f64).clamp(0.0, 1.0)
        }
    }
}

/// MERGEGYM-inspired open-time conflict risk predictor trained from historical [`LineageRecord`]s.
///
/// Aggregates:
/// - Per-file hotspot conflict rates
/// - Unordered cross-branch file pair co-occurrence conflict priors
/// - Lineage-union file overlap between candidate tasks
#[derive(Debug, Clone, Default)]
pub struct ConflictRiskPredictor {
    total_records: usize,
    file_stats: BTreeMap<String, ConflictStats>,
    pair_stats: BTreeMap<(String, String), ConflictStats>,
}

impl ConflictRiskPredictor {
    /// Build a [`ConflictRiskPredictor`] from historical [`LineageRecord`] entries.
    pub fn from_records(records: &[LineageRecord]) -> Self {
        let mut predictor = Self {
            total_records: records.len(),
            file_stats: BTreeMap::new(),
            pair_stats: BTreeMap::new(),
        };

        for rec in records {
            let files_a: BTreeSet<String> = rec
                .authored_files_a
                .iter()
                .map(|p| normalize_path(p))
                .filter(|p| !p.is_empty())
                .collect();
            let files_b: BTreeSet<String> = rec
                .authored_files_b
                .iter()
                .map(|p| normalize_path(p))
                .filter(|p| !p.is_empty())
                .collect();
            let conflict_set: BTreeSet<String> = rec
                .conflict_files
                .iter()
                .map(|p| normalize_path(p))
                .filter(|p| !p.is_empty())
                .collect();

            // 1. Update per-file hotspot statistics across the union of touched/conflicting files.
            let mut all_files: BTreeSet<String> = files_a.union(&files_b).cloned().collect();
            all_files.extend(conflict_set.iter().cloned());

            for file in &all_files {
                let entry = predictor.file_stats.entry(file.clone()).or_default();
                entry.exposures += 1;
                let file_conflicted = conflict_set.contains(file)
                    || (rec.conflicted && files_a.contains(file) && files_b.contains(file));
                if file_conflicted {
                    entry.conflicts += 1;
                }
            }

            // 2. Update unordered cross-branch co-occurrence pair priors.
            // Deduplicate pairs per record so symmetric (a, b) / (b, a) only counts once.
            let mut seen_pairs: BTreeSet<(String, String)> = BTreeSet::new();
            for fa in &files_a {
                for fb in &files_b {
                    let pair = canonical_pair(fa, fb);
                    if seen_pairs.insert(pair.clone()) {
                        let entry = predictor.pair_stats.entry(pair).or_default();
                        entry.exposures += 1;
                        let pair_conflicted = rec.conflicted
                            && (conflict_set.is_empty()
                                || conflict_set.contains(fa)
                                || conflict_set.contains(fb)
                                || !rec.structural_conflicts.is_empty());
                        if pair_conflicted {
                            entry.conflicts += 1;
                        }
                    }
                }
            }
        }

        predictor
    }

    /// Total number of historical lineage records incorporated into this predictor.
    pub fn total_records(&self) -> usize {
        self.total_records
    }

    /// Historical conflict hotspot rate (`0.0..=1.0`) for a single file path.
    pub fn file_hotspot_rate(&self, path: &str) -> f64 {
        let norm = normalize_path(path);
        self.file_stats
            .get(&norm)
            .copied()
            .unwrap_or_default()
            .rate()
    }

    /// Historical co-occurrence conflict rate (`0.0..=1.0`) for an unordered pair of file paths.
    pub fn pair_conflict_rate(&self, path_a: &str, path_b: &str) -> f64 {
        let pair = canonical_pair(&normalize_path(path_a), &normalize_path(path_b));
        self.pair_stats
            .get(&pair)
            .copied()
            .unwrap_or_default()
            .rate()
    }

    /// Score the open-time conflict risk (`0.0..=1.0`) of running `task_a` and `task_b` concurrently.
    pub fn score_candidate_pair(
        &self,
        task_a: &CandidateTask,
        task_b: &CandidateTask,
    ) -> RiskScore {
        let union_a = task_a.lineage_union_files();
        let union_b = task_b.lineage_union_files();

        let overlapping_files: Vec<String> = union_a.intersection(&union_b).cloned().collect();

        // Lineage-union overlap (Szymkiewicz–Simpson overlap coefficient).
        let min_len = union_a.len().min(union_b.len());
        let lineage_union_overlap = if min_len == 0 {
            0.0
        } else {
            (overlapping_files.len() as f64 / min_len as f64).clamp(0.0, 1.0)
        };

        // Hotspot risk across overlapping files.
        let mut hotspot_score: f64 = 0.0;
        let mut hottest_file: Option<(String, f64)> = None;
        for file in &overlapping_files {
            let rate = self.file_hotspot_rate(file);
            if rate > hotspot_score {
                hotspot_score = rate;
                hottest_file = Some((file.clone(), rate));
            }
        }

        // Co-occurrence conflict prior across all cross-task file pairs (fa ∈ U(a), fb ∈ U(b)).
        let mut cooccurrence_prior: f64 = 0.0;
        let mut riskiest_pair: Option<(String, String, f64)> = None;
        for fa in &union_a {
            for fb in &union_b {
                let rate = self.pair_conflict_rate(fa, fb);
                if rate > cooccurrence_prior {
                    cooccurrence_prior = rate;
                    riskiest_pair = Some((fa.clone(), fb.clone(), rate));
                }
            }
        }

        // Combine signals via noisy-OR so any strong evidence elevates risk cleanly in 0.0..=1.0:
        // - Direct lineage-union overlap contributes a baseline 0.45 risk even with cold history.
        // - Empirical hotspot rate on overlapping files adds up to 0.70 independent risk.
        // - Historical co-occurrence pair conflict prior adds up to 0.85 independent risk
        //   (capturing both same-file and cross-file structural collisions).
        let p_overlap = (0.45 * lineage_union_overlap).clamp(0.0, 1.0);
        let p_hotspot = (0.70 * hotspot_score).clamp(0.0, 1.0);
        let p_cooccur = (0.85 * cooccurrence_prior).clamp(0.0, 1.0);
        let score =
            (1.0 - (1.0 - p_overlap) * (1.0 - p_hotspot) * (1.0 - p_cooccur)).clamp(0.0, 1.0);

        let mut reasons = Vec::new();
        if !overlapping_files.is_empty() {
            reasons.push(format!(
                "lineage-union overlap on {} file(s): {}",
                overlapping_files.len(),
                overlapping_files.join(", ")
            ));
        }
        if let Some((file, rate)) = hottest_file
            && rate > 0.0
        {
            reasons.push(format!(
                "file hotspot '{file}' historical conflict rate {:.0}%",
                rate * 100.0
            ));
        }
        if let Some((fa, fb, rate)) = riskiest_pair
            && rate > 0.0
        {
            reasons.push(format!(
                "co-occurrence prior ({fa} x {fb}) historical conflict rate {:.0}%",
                rate * 100.0
            ));
        }

        RiskScore {
            score,
            lineage_union_overlap,
            hotspot_score,
            cooccurrence_prior,
            overlapping_files,
            reasons,
        }
    }
}

/// Pairwise risk assessment emitted alongside an [`ExecutionPlan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairRiskAssessment {
    pub task_a: String,
    pub task_b: String,
    pub risk: RiskScore,
    pub serialized: bool,
}

/// A single parallel wave of low-risk tasks in an [`ExecutionPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionWave {
    /// 1-indexed wave number.
    pub wave_index: usize,
    /// Task IDs safe to execute concurrently within this wave.
    pub task_ids: Vec<String>,
}

/// Recommended parallel/sequential execution plan produced by [`plan_execution_queue`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionPlan {
    pub threshold: f64,
    pub waves: Vec<ExecutionWave>,
    pub pairwise_risks: Vec<PairRiskAssessment>,
}

/// Partition `candidates` into parallel [`ExecutionWave`]s using greedy wave coloring (`agh plan-queue`).
///
/// Any pair of tasks whose predicted conflict risk is `>= threshold` is guaranteed to be placed
/// into different sequential waves, while independent / low-risk tasks are packed into the
/// earliest compatible parallel wave.
pub fn plan_execution_queue(
    candidates: &[CandidateTask],
    predictor: &ConflictRiskPredictor,
    threshold: f64,
) -> ExecutionPlan {
    let clamped_threshold = threshold.clamp(0.0, 1.0);
    let n = candidates.len();

    let mut pairwise_risks = Vec::new();
    let mut collides = vec![vec![false; n]; n];
    let mut degree = vec![0usize; n];

    for i in 0..n {
        for j in (i + 1)..n {
            let risk = predictor.score_candidate_pair(&candidates[i], &candidates[j]);
            let is_high_risk = risk.score >= clamped_threshold;
            if is_high_risk {
                collides[i][j] = true;
                collides[j][i] = true;
                degree[i] += 1;
                degree[j] += 1;
            }
            pairwise_risks.push(PairRiskAssessment {
                task_a: candidates[i].id.clone(),
                task_b: candidates[j].id.clone(),
                risk,
                serialized: is_high_risk,
            });
        }
    }

    // Order candidates by descending priority, then descending conflict degree (Welsh-Powell),
    // then ascending task ID for deterministic wave assignment.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        candidates[b]
            .priority
            .cmp(&candidates[a].priority)
            .then_with(|| degree[b].cmp(&degree[a]))
            .then_with(|| candidates[a].id.cmp(&candidates[b].id))
    });

    let mut raw_waves: Vec<Vec<usize>> = Vec::new();
    for idx in order {
        let mut placed = false;
        for wave in &mut raw_waves {
            if wave.iter().all(|&member| !collides[idx][member]) {
                wave.push(idx);
                placed = true;
                break;
            }
        }
        if !placed {
            raw_waves.push(vec![idx]);
        }
    }

    let waves = raw_waves
        .into_iter()
        .enumerate()
        .map(|(w_idx, members)| ExecutionWave {
            wave_index: w_idx + 1,
            task_ids: members
                .into_iter()
                .map(|m| candidates[m].id.clone())
                .collect(),
        })
        .collect();

    ExecutionPlan {
        threshold: clamped_threshold,
        waves,
        pairwise_risks,
    }
}

/// Format an [`ExecutionPlan`] as a concise human-readable summary for `agh plan-queue`.
pub fn format_execution_plan(plan: &ExecutionPlan) -> String {
    let mut out = format!(
        "Execution Plan ({} wave(s), risk threshold {:.2}):\n",
        plan.waves.len(),
        plan.threshold
    );
    for wave in &plan.waves {
        out.push_str(&format!(
            "  Wave {}: [{}]\n",
            wave.wave_index,
            wave.task_ids.join(", ")
        ));
    }
    let serialized: Vec<&PairRiskAssessment> = plan
        .pairwise_risks
        .iter()
        .filter(|p| p.serialized)
        .collect();
    if !serialized.is_empty() {
        out.push_str("Serialized high-risk pairs:\n");
        for pair in serialized {
            out.push_str(&format!(
                "  - {} x {} (risk={:.2})\n",
                pair.task_a, pair.task_b, pair.risk.score
            ));
        }
    }
    out
}

fn normalize_path(path: &str) -> String {
    path.trim().trim_start_matches("./").replace('\\', "/")
}

fn canonical_pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}
