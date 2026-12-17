//! ChangeIntent pre-write admission & dynamic scope promotion (Claim Plane, Phase 3-1 / #14).
//!
//! Separates probabilistic LLM planning from deterministic write authority by validating
//! `ChangeIntent` declarations against active intents stored in `refs/agh/intents/<id>`
//! under an atomic `FileLock` transaction on `.git/agh/intents.lock`.

use agh_core::error::{AghError, Result};
use agh_core::git_exec::GitRepo;
use agh_core::lock::{FileLock, SharedFileLock};
use agh_core::types::{
    AccessMode, AdmissionDecision, ChangeIntent, LineRange, ResourceRef, ScopeOperation,
    now_unix_secs,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;

/// Git ref prefix for persisted `ChangeIntent` records.
pub const INTENTS_REF_PREFIX: &str = "refs/agh/intents/";
const INTENT_BLOB_NAME: &str = "intent.json";
const LOCK_FILE_NAME: &str = "intents.lock";

/// Detailed conflict or dependency edge found against an active peer intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictDetail {
    pub peer_intent_id: String,
    pub decision: AdmissionDecision,
    pub candidate_resource: ResourceRef,
    pub peer_resource: ResourceRef,
    pub reason: String,
}

/// Constraint attached to a `ParallelWithConstraint` admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeConstraint {
    pub peer_intent_id: String,
    pub path: String,
    pub description: String,
}

/// Deterministic outcome returned by `AdmissionEngine::admit`, `evaluate`, and
/// `promote_contingent_scope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionOutcome {
    pub decision: AdmissionDecision,
    pub admitted: bool,
    pub intent: ChangeIntent,
    pub conflicts: Vec<ConflictDetail>,
    pub constraints: Vec<ScopeConstraint>,
    pub reason: Option<String>,
}

/// Deterministic Claim Plane admission engine backed by Git refs and file locks.
#[derive(Debug, Clone)]
pub struct AdmissionEngine {
    repo: GitRepo,
}

impl AdmissionEngine {
    /// Create a new `AdmissionEngine` bound to `repo`.
    pub fn new(repo: GitRepo) -> Self {
        Self { repo }
    }

    /// Borrow the underlying `GitRepo`.
    pub fn repo(&self) -> &GitRepo {
        &self.repo
    }

    /// Returns `true` when an `AdmissionDecision` permits concurrent execution.
    pub fn is_admitted(decision: &AdmissionDecision) -> bool {
        !matches!(
            decision,
            AdmissionDecision::Serialize | AdmissionDecision::Reject
        )
    }

    /// Atomically evaluate and, if admitted, persist a `ChangeIntent` into
    /// `refs/agh/intents/<id>`.
    ///
    /// Contingent operations (`contingent_ops`) do not reserve write ownership during
    /// initial admission. On `Serialize` or `Reject`, no ref is created or modified.
    pub fn admit(&self, mut intent: ChangeIntent) -> Result<AdmissionOutcome> {
        let _guard = self.lock_exclusive()?;

        let all_intents = self.load_all_intents_unlocked()?;
        let now = now_unix_secs();

        // Reject duplicate active intent IDs so admission cannot silently overwrite a live lease.
        if all_intents
            .iter()
            .any(|existing| existing.id == intent.id && is_active(existing, now))
        {
            return Ok(AdmissionOutcome {
                decision: AdmissionDecision::Reject,
                admitted: false,
                intent,
                conflicts: Vec::new(),
                constraints: Vec::new(),
                reason: Some("active intent with the same id already exists".to_string()),
            });
        }

        let max_token = max_fencing_token(&all_intents);
        if intent.version == 0 {
            intent.version = 1;
        }
        if intent.fencing_token <= max_token {
            intent.fencing_token = max_token
                .checked_add(1)
                .ok_or_else(|| AghError::Storage("sequence overflow".into()))?;
        }

        let active_peers: Vec<&ChangeIntent> = all_intents
            .iter()
            .filter(|peer| peer.id != intent.id && is_active(peer, now))
            .collect();

        let outcome = self.evaluate_against_peers(&intent, &active_peers);
        if outcome.admitted {
            self.persist_intent_unlocked(&outcome.intent, "admit")?;
        }
        Ok(outcome)
    }

    /// Perform a read-only admission check without persisting the intent.
    pub fn evaluate(&self, intent: &ChangeIntent) -> Result<AdmissionOutcome> {
        let _guard = self.lock_shared()?;

        let all_intents = self.load_all_intents_unlocked()?;
        let now = now_unix_secs();
        let active_peers: Vec<&ChangeIntent> = all_intents
            .iter()
            .filter(|peer| peer.id != intent.id && is_active(peer, now))
            .collect();

        Ok(self.evaluate_against_peers(intent, &active_peers))
    }

    /// Atomically promote a matching operation from `contingent_ops` into `committed_ops`.
    ///
    /// Increments `version` and assigns a strictly monotonic `fencing_token`, then re-runs
    /// admission against all other active intents. Commits to `refs/agh/intents/<intent_id>`
    /// ONLY if admitted; on denial (`Serialize` or `Reject`), the previously persisted intent
    /// is left completely unchanged.
    pub fn promote_contingent_scope(
        &self,
        intent_id: &str,
        requested_resource: &ResourceRef,
    ) -> Result<AdmissionOutcome> {
        validate_intent_id(intent_id)?;

        let _guard = self.lock_exclusive()?;

        let all_intents = self.load_all_intents_unlocked()?;
        let prior = all_intents
            .iter()
            .find(|it| it.id == intent_id)
            .cloned()
            .ok_or_else(|| AghError::NotFound {
                kind: "intent".to_string(),
                id: intent_id.to_string(),
            })?;

        let mut candidate = prior.clone();
        promote_matching_contingent_op(&mut candidate, requested_resource)?;

        let max_token = max_fencing_token(&all_intents).max(candidate.fencing_token);
        candidate.version = candidate
            .version
            .checked_add(1)
            .ok_or_else(|| AghError::Storage("sequence overflow".into()))?;
        candidate.fencing_token = max_token
            .checked_add(1)
            .ok_or_else(|| AghError::Storage("sequence overflow".into()))?;

        let now = now_unix_secs();
        let active_peers: Vec<&ChangeIntent> = all_intents
            .iter()
            .filter(|peer| peer.id != candidate.id && is_active(peer, now))
            .collect();

        let outcome = self.evaluate_against_peers(&candidate, &active_peers);
        if outcome.admitted {
            self.persist_intent_unlocked(&outcome.intent, "promote")?;
            Ok(outcome)
        } else {
            // Leave prior intent completely unchanged on denial.
            Ok(AdmissionOutcome {
                decision: outcome.decision,
                admitted: false,
                intent: prior,
                conflicts: outcome.conflicts,
                constraints: outcome.constraints,
                reason: outcome.reason,
            })
        }
    }

    /// Mark all transitive downstream dependent intents of `producer_id` as `stale = true`.
    ///
    /// Downstream edges include both explicit `dependencies` declarations and implicit
    /// contract consumer->producer edges (where a peer reads a `ResourceRef::Contract`
    /// that an upstream intent mutates). Returns the sorted IDs of intents newly marked stale.
    pub fn propagate_staleness(&self, producer_id: &str) -> Result<Vec<String>> {
        validate_intent_id(producer_id)?;

        let _guard = self.lock_exclusive()?;

        let all_intents = self.load_all_intents_unlocked()?;
        let mut by_id: BTreeMap<String, ChangeIntent> = all_intents
            .into_iter()
            .map(|it| (it.id.clone(), it))
            .collect();

        // Build reverse adjacency list: producer -> sorted set of direct downstream dependents.
        let mut dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for intent in by_id.values() {
            for dep_id in &intent.dependencies {
                dependents
                    .entry(dep_id.clone())
                    .or_default()
                    .insert(intent.id.clone());
            }
        }

        // Also include implicit contract producer -> consumer edges.
        let contract_producers = collect_contract_producers(&by_id);
        for intent in by_id.values() {
            for op in &intent.committed_ops {
                if op.mode == AccessMode::Read
                    && let ResourceRef::Contract { symbol, .. } = &op.resource
                    && let Some(producers) = contract_producers.get(symbol)
                {
                    for prod_id in producers {
                        if prod_id != &intent.id {
                            dependents
                                .entry(prod_id.clone())
                                .or_default()
                                .insert(intent.id.clone());
                        }
                    }
                }
            }
        }

        // BFS from producer_id to find all transitive downstream dependents.
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        visited.insert(producer_id.to_string());
        queue.push_back(producer_id.to_string());

        let mut downstream: BTreeSet<String> = BTreeSet::new();
        while let Some(current) = queue.pop_front() {
            if let Some(children) = dependents.get(&current) {
                for child in children {
                    if visited.insert(child.clone()) {
                        downstream.insert(child.clone());
                        queue.push_back(child.clone());
                    }
                }
            }
        }

        let mut newly_staled = Vec::new();
        for id in downstream {
            if let Some(intent) = by_id.get_mut(&id)
                && !intent.stale
            {
                intent.stale = true;
                self.persist_intent_unlocked(intent, "propagate-staleness")?;
                newly_staled.push(id);
            }
        }

        Ok(newly_staled)
    }

    /// Read a single `ChangeIntent` by ID from `refs/agh/intents/<intent_id>`.
    pub fn get_intent(&self, intent_id: &str) -> Result<Option<ChangeIntent>> {
        validate_intent_id(intent_id)?;

        let _guard = self.lock_shared()?;

        let ref_name = intent_ref_name(intent_id);
        let Some(oid) = self.repo.rev_parse_opt(&ref_name) else {
            return Ok(None);
        };
        let intent = self.read_intent_at_oid(&oid)?;
        Ok(Some(intent))
    }

    /// List all persisted intents sorted by ID.
    pub fn list_intents(&self) -> Result<Vec<ChangeIntent>> {
        let _guard = self.lock_shared()?;
        self.load_all_intents_unlocked()
    }

    /// List all non-expired active intents sorted by ID.
    pub fn list_active_intents(&self) -> Result<Vec<ChangeIntent>> {
        let now = now_unix_secs();
        let intents = self.list_intents()?;
        Ok(intents
            .into_iter()
            .filter(|it| is_active(it, now))
            .collect())
    }

    /// Release (delete) an intent ref if it exists. Returns `true` if removed.
    pub fn release_intent(&self, intent_id: &str) -> Result<bool> {
        validate_intent_id(intent_id)?;

        let _guard = self.lock_exclusive()?;

        let ref_name = intent_ref_name(intent_id);
        let Some(old_oid) = self.repo.rev_parse_opt(&ref_name) else {
            return Ok(false);
        };
        self.repo.run(&["update-ref", "-d", &ref_name, &old_oid])?;
        Ok(true)
    }

    fn lock_exclusive(&self) -> Result<FileLock> {
        let agh_dir = self.repo.agh_dir();
        fs::create_dir_all(&agh_dir)?;
        Ok(FileLock::lock_exclusive(agh_dir.join(LOCK_FILE_NAME))?)
    }

    fn lock_shared(&self) -> Result<SharedFileLock> {
        let agh_dir = self.repo.agh_dir();
        fs::create_dir_all(&agh_dir)?;
        Ok(SharedFileLock::lock_shared_or_create(
            agh_dir.join(LOCK_FILE_NAME),
        )?)
    }

    fn load_all_intents_unlocked(&self) -> Result<Vec<ChangeIntent>> {
        let mut refs = self.repo.list_refs(INTENTS_REF_PREFIX)?;
        refs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut intents = Vec::with_capacity(refs.len());
        for (_ref_name, oid) in refs {
            intents.push(self.read_intent_at_oid(&oid)?);
        }
        intents.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(intents)
    }

    fn read_intent_at_oid(&self, oid: &str) -> Result<ChangeIntent> {
        let spec = format!("{oid}:{INTENT_BLOB_NAME}");
        let bytes = self.repo.cat_file(&spec)?;
        let intent: ChangeIntent = serde_json::from_slice(&bytes)?;
        Ok(intent)
    }

    fn persist_intent_unlocked(&self, intent: &ChangeIntent, action: &str) -> Result<()> {
        let ref_name = intent_ref_name(&intent.id);
        let old_oid = self.repo.rev_parse_opt(&ref_name);

        let payload = serde_json::to_vec_pretty(intent)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self
            .repo
            .write_single_file_tree(INTENT_BLOB_NAME, &blob_oid)?;
        let message = format!(
            "intent({}): {} v{} token={}\n",
            intent.id, action, intent.version, intent.fencing_token
        );
        let commit_oid = self
            .repo
            .commit_tree(&tree_oid, old_oid.as_deref(), &message)?;
        self.repo
            .update_ref(&ref_name, &commit_oid, old_oid.as_deref())?;
        Ok(())
    }

    fn evaluate_against_peers(
        &self,
        candidate: &ChangeIntent,
        active_peers: &[&ChangeIntent],
    ) -> AdmissionOutcome {
        if let Err(err) = validate_intent_id(&candidate.id) {
            return rejected_outcome(candidate.clone(), err.to_string());
        }

        if let Err(reason) = self.validate_base_commit(&candidate.base_commit) {
            return rejected_outcome(candidate.clone(), reason);
        }

        if let Err(reason) = validate_scope_ranges(&candidate.committed_ops)
            .and_then(|()| validate_scope_ranges(&candidate.contingent_ops))
        {
            return rejected_outcome(candidate.clone(), reason);
        }

        if let Some(cycle_msg) = detect_dependency_cycle(candidate, active_peers) {
            return rejected_outcome(candidate.clone(), cycle_msg);
        }

        let mut overall = AdmissionDecision::Independent;
        let mut conflicts = Vec::new();
        let mut constraints = Vec::new();

        for peer in active_peers {
            for cand_op in &candidate.committed_ops {
                for peer_op in &peer.committed_ops {
                    let pair = evaluate_op_pair(cand_op, peer_op);
                    if pair.decision == AdmissionDecision::Independent {
                        continue;
                    }

                    if decision_rank(&pair.decision) > decision_rank(&overall) {
                        overall = pair.decision.clone();
                    }

                    if pair.decision == AdmissionDecision::ParallelWithConstraint
                        && let Some(path) = resource_path(&cand_op.resource)
                    {
                        constraints.push(ScopeConstraint {
                            peer_intent_id: peer.id.clone(),
                            path: path.to_string(),
                            description: pair.reason.clone(),
                        });
                    }

                    if matches!(
                        pair.decision,
                        AdmissionDecision::Serialize
                            | AdmissionDecision::Reject
                            | AdmissionDecision::ContractDependency
                            | AdmissionDecision::NotifyOnChange
                    ) {
                        conflicts.push(ConflictDetail {
                            peer_intent_id: peer.id.clone(),
                            decision: pair.decision,
                            candidate_resource: cand_op.resource.clone(),
                            peer_resource: peer_op.resource.clone(),
                            reason: pair.reason,
                        });
                    }
                }
            }
        }

        let admitted = Self::is_admitted(&overall);
        let reason = if !admitted {
            conflicts
                .iter()
                .find(|c| c.decision == overall)
                .map(|c| c.reason.clone())
        } else {
            None
        };

        AdmissionOutcome {
            decision: overall,
            admitted,
            intent: candidate.clone(),
            conflicts,
            constraints,
            reason,
        }
    }

    fn validate_base_commit(&self, base_commit: &str) -> std::result::Result<(), String> {
        let trimmed = base_commit.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.chars().any(char::is_whitespace)
        {
            return Err(format!("missing or malformed base_commit: '{base_commit}'"));
        }

        let commit_spec = format!("{trimmed}^{{commit}}");
        if self.repo.rev_parse_opt(&commit_spec).is_none() {
            return Err(format!(
                "base_commit '{base_commit}' does not resolve to a valid commit in repository"
            ));
        }

        Ok(())
    }
}

struct PairEvaluation {
    decision: AdmissionDecision,
    reason: String,
}

fn evaluate_op_pair(cand: &ScopeOperation, peer: &ScopeOperation) -> PairEvaluation {
    let cand_mut = is_mutating(cand.mode);
    let peer_mut = is_mutating(peer.mode);

    match (&cand.resource, &peer.resource) {
        (
            ResourceRef::Contract {
                symbol: s1,
                signature_hash: h1,
            },
            ResourceRef::Contract {
                symbol: s2,
                signature_hash: h2,
            },
        ) => {
            if s1 != s2 {
                return independent();
            }
            if cand_mut && peer_mut {
                return PairEvaluation {
                    decision: AdmissionDecision::Serialize,
                    reason: format!("concurrent mutations on shared contract '{s1}'"),
                };
            }
            if cand_mut || peer_mut {
                return PairEvaluation {
                    decision: AdmissionDecision::ContractDependency,
                    reason: format!("shared contract producer/consumer edge on '{s1}'"),
                };
            }
            if h1 == h2 {
                PairEvaluation {
                    decision: AdmissionDecision::CompatibleOverlap,
                    reason: format!("compatible read-only overlap on contract '{s1}'"),
                }
            } else {
                PairEvaluation {
                    decision: AdmissionDecision::Reject,
                    reason: format!(
                        "incompatible contract signature hashes for '{s1}': '{h1}' vs '{h2}'"
                    ),
                }
            }
        }
        (ResourceRef::Contract { .. }, _) | (_, ResourceRef::Contract { .. }) => independent(),
        (r1, r2) => {
            let (Some(p1), Some(p2)) = (resource_path(r1), resource_path(r2)) else {
                return independent();
            };
            if p1 != p2 {
                return independent();
            }

            if !cand_mut && !peer_mut {
                return PairEvaluation {
                    decision: AdmissionDecision::CompatibleOverlap,
                    reason: format!("compatible concurrent reads on '{p1}'"),
                };
            }

            match (r1, r2) {
                (ResourceRef::Region { range: a, .. }, ResourceRef::Region { range: b, .. }) => {
                    if a.overlaps(b) {
                        if cand_mut && peer_mut {
                            PairEvaluation {
                                decision: AdmissionDecision::Serialize,
                                reason: format!(
                                    "overlapping write regions on '{p1}' ({}-{} vs {}-{})",
                                    a.start, a.end, b.start, b.end
                                ),
                            }
                        } else {
                            PairEvaluation {
                                decision: AdmissionDecision::NotifyOnChange,
                                reason: format!(
                                    "read/write overlap on '{p1}' ({}-{} vs {}-{})",
                                    a.start, a.end, b.start, b.end
                                ),
                            }
                        }
                    } else {
                        PairEvaluation {
                            decision: AdmissionDecision::ParallelWithConstraint,
                            reason: format!(
                                "disjoint regions on '{p1}' ({}-{} vs {}-{})",
                                a.start, a.end, b.start, b.end
                            ),
                        }
                    }
                }
                (
                    ResourceRef::Symbol {
                        qualified_name: n1, ..
                    },
                    ResourceRef::Symbol {
                        qualified_name: n2, ..
                    },
                ) => {
                    if n1 == n2 {
                        if cand_mut && peer_mut {
                            PairEvaluation {
                                decision: AdmissionDecision::Serialize,
                                reason: format!("overlapping symbol writes on '{p1}::{n1}'"),
                            }
                        } else {
                            PairEvaluation {
                                decision: AdmissionDecision::NotifyOnChange,
                                reason: format!("read/write overlap on symbol '{p1}::{n1}'"),
                            }
                        }
                    } else {
                        PairEvaluation {
                            decision: AdmissionDecision::ParallelWithConstraint,
                            reason: format!("disjoint symbols on '{p1}' ('{n1}' vs '{n2}')"),
                        }
                    }
                }
                (ResourceRef::File { .. }, _) | (_, ResourceRef::File { .. }) => {
                    if cand_mut && peer_mut {
                        PairEvaluation {
                            decision: AdmissionDecision::Serialize,
                            reason: format!("broad file-level write overlap on '{p1}'"),
                        }
                    } else if is_destructive(cand.mode) || is_destructive(peer.mode) {
                        PairEvaluation {
                            decision: AdmissionDecision::Serialize,
                            reason: format!("destructive file-level operation on '{p1}'"),
                        }
                    } else {
                        PairEvaluation {
                            decision: AdmissionDecision::NotifyOnChange,
                            reason: format!("file-level read/write overlap on '{p1}'"),
                        }
                    }
                }
                // Region vs Symbol on the same file: conservatively treat as potentially overlapping.
                _ => {
                    if cand_mut && peer_mut {
                        PairEvaluation {
                            decision: AdmissionDecision::Serialize,
                            reason: format!(
                                "conservative serialization for mixed region/symbol writes on '{p1}'"
                            ),
                        }
                    } else {
                        PairEvaluation {
                            decision: AdmissionDecision::NotifyOnChange,
                            reason: format!("mixed region/symbol read/write overlap on '{p1}'"),
                        }
                    }
                }
            }
        }
    }
}

fn promote_matching_contingent_op(
    intent: &mut ChangeIntent,
    requested: &ResourceRef,
) -> Result<()> {
    if let ResourceRef::Region { range, path } = requested
        && (range.start == 0 || range.start > range.end)
    {
        return Err(AghError::InvalidArgument(format!(
            "invalid line range {}-{} for '{path}'",
            range.start, range.end
        )));
    }

    // 1. Exact resource match: move directly from contingent_ops into committed_ops.
    if let Some(pos) = intent
        .contingent_ops
        .iter()
        .position(|op| &op.resource == requested)
    {
        let op = intent.contingent_ops.remove(pos);
        if !intent.committed_ops.contains(&op) {
            intent.committed_ops.push(op);
        }
        return Ok(());
    }

    // 2. Broader contingent scope (e.g., contingent File covering a requested Region/Symbol,
    //    or an enclosing contingent Region): add a narrowed committed op with the same AccessMode.
    if let Some(covering) = intent
        .contingent_ops
        .iter()
        .find(|op| resource_covers(&op.resource, requested))
    {
        let promoted = ScopeOperation {
            mode: covering.mode,
            resource: requested.clone(),
        };
        if !intent.committed_ops.contains(&promoted) {
            intent.committed_ops.push(promoted);
        }
        return Ok(());
    }

    Err(AghError::ScopeViolation(format!(
        "requested resource is not declared in contingent_ops of intent '{}'",
        intent.id
    )))
}

fn resource_covers(broader: &ResourceRef, target: &ResourceRef) -> bool {
    match (broader, target) {
        (ResourceRef::File { path: p1 }, ResourceRef::File { path: p2 })
        | (ResourceRef::File { path: p1 }, ResourceRef::Region { path: p2, .. })
        | (ResourceRef::File { path: p1 }, ResourceRef::Symbol { path: p2, .. }) => {
            normalize_path(p1) == normalize_path(p2)
        }
        (
            ResourceRef::Region {
                path: p1,
                range: r1,
            },
            ResourceRef::Region {
                path: p2,
                range: r2,
            },
        ) => normalize_path(p1) == normalize_path(p2) && r1.start <= r2.start && r2.end <= r1.end,
        _ => false,
    }
}

fn detect_dependency_cycle(
    candidate: &ChangeIntent,
    active_peers: &[&ChangeIntent],
) -> Option<String> {
    let mut graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut all_nodes: Vec<&ChangeIntent> = Vec::with_capacity(active_peers.len() + 1);
    all_nodes.extend(active_peers.iter().copied());
    all_nodes.push(candidate);

    // Explicit dependency edges: A -> B means A depends on B.
    for node in &all_nodes {
        let entry = graph.entry(node.id.clone()).or_default();
        for dep in &node.dependencies {
            if dep == &node.id {
                return Some(format!(
                    "cyclic dependency detected: intent '{}' depends on itself",
                    node.id
                ));
            }
            entry.insert(dep.clone());
        }
    }

    // Implicit contract dependency edges: consumer -> producer.
    let mut producers_by_symbol: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for node in &all_nodes {
        for op in &node.committed_ops {
            if is_mutating(op.mode)
                && let ResourceRef::Contract { symbol, .. } = &op.resource
            {
                producers_by_symbol
                    .entry(symbol.as_str())
                    .or_default()
                    .push(node.id.as_str());
            }
        }
    }

    for node in &all_nodes {
        for op in &node.committed_ops {
            if op.mode == AccessMode::Read
                && let ResourceRef::Contract { symbol, .. } = &op.resource
                && let Some(producers) = producers_by_symbol.get(symbol.as_str())
            {
                for producer_id in producers {
                    if *producer_id != node.id.as_str() {
                        graph
                            .entry(node.id.clone())
                            .or_default()
                            .insert((*producer_id).to_string());
                    }
                }
            }
        }
    }

    // Standard 3-color DFS cycle detection over deterministically ordered nodes.
    let mut state: BTreeMap<String, u8> = BTreeMap::new(); // 0 = unvisited, 1 = visiting, 2 = done
    let keys: Vec<String> = graph.keys().cloned().collect();
    for node in keys {
        if state.get(&node).copied().unwrap_or(0) == 0
            && let Some(cycle) = dfs_cycle(&node, &graph, &mut state)
        {
            return Some(format!("cyclic dependency detected involving '{cycle}'"));
        }
    }
    None
}

fn dfs_cycle(
    node: &str,
    graph: &BTreeMap<String, BTreeSet<String>>,
    state: &mut BTreeMap<String, u8>,
) -> Option<String> {
    state.insert(node.to_string(), 1);
    if let Some(neighbors) = graph.get(node) {
        for next in neighbors {
            match state.get(next).copied().unwrap_or(0) {
                1 => return Some(next.clone()),
                0 => {
                    if let Some(found) = dfs_cycle(next, graph, state) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
    }
    state.insert(node.to_string(), 2);
    None
}

fn collect_contract_producers(
    by_id: &BTreeMap<String, ChangeIntent>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut producers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for intent in by_id.values() {
        for op in &intent.committed_ops {
            if is_mutating(op.mode)
                && let ResourceRef::Contract { symbol, .. } = &op.resource
            {
                producers
                    .entry(symbol.clone())
                    .or_default()
                    .insert(intent.id.clone());
            }
        }
    }
    producers
}

fn validate_scope_ranges(ops: &[ScopeOperation]) -> std::result::Result<(), String> {
    for op in ops {
        if let ResourceRef::Region { path, range } = &op.resource
            && !is_valid_range(*range)
        {
            return Err(format!(
                "invalid line range {}-{} on '{path}' (must be 1-indexed with start <= end)",
                range.start, range.end
            ));
        }
    }
    Ok(())
}

fn is_valid_range(range: LineRange) -> bool {
    range.start >= 1 && range.start <= range.end
}

fn validate_intent_id(intent_id: &str) -> Result<()> {
    if intent_id.is_empty()
        || intent_id.starts_with('/')
        || intent_id.ends_with('/')
        || intent_id.starts_with('.')
        || intent_id.ends_with('.')
        || intent_id.contains("..")
        || intent_id.contains("//")
        || intent_id.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
    {
        return Err(AghError::InvalidArgument(format!(
            "invalid intent id for git ref: '{intent_id}'"
        )));
    }
    Ok(())
}

fn intent_ref_name(intent_id: &str) -> String {
    format!("{INTENTS_REF_PREFIX}{intent_id}")
}

fn is_active(intent: &ChangeIntent, now: u64) -> bool {
    intent.lease_expires_at == 0 || intent.lease_expires_at > now
}

fn max_fencing_token(intents: &[ChangeIntent]) -> u64 {
    intents.iter().map(|it| it.fencing_token).max().unwrap_or(0)
}

fn is_mutating(mode: AccessMode) -> bool {
    matches!(
        mode,
        AccessMode::Write | AccessMode::Extend | AccessMode::Delete | AccessMode::Rename
    )
}

fn is_destructive(mode: AccessMode) -> bool {
    matches!(mode, AccessMode::Delete | AccessMode::Rename)
}

fn resource_path(resource: &ResourceRef) -> Option<&str> {
    match resource {
        ResourceRef::File { path }
        | ResourceRef::Region { path, .. }
        | ResourceRef::Symbol { path, .. } => Some(normalize_path(path)),
        ResourceRef::Contract { .. } => None,
    }
}

fn normalize_path(path: &str) -> &str {
    path.strip_prefix("./").unwrap_or(path)
}

fn decision_rank(decision: &AdmissionDecision) -> u8 {
    match decision {
        AdmissionDecision::Independent => 0,
        AdmissionDecision::CompatibleOverlap => 1,
        AdmissionDecision::NotifyOnChange => 2,
        AdmissionDecision::ParallelWithConstraint => 3,
        AdmissionDecision::ContractDependency => 4,
        AdmissionDecision::Serialize => 5,
        AdmissionDecision::Reject => 6,
    }
}

fn independent() -> PairEvaluation {
    PairEvaluation {
        decision: AdmissionDecision::Independent,
        reason: String::new(),
    }
}

fn rejected_outcome(intent: ChangeIntent, reason: String) -> AdmissionOutcome {
    AdmissionOutcome {
        decision: AdmissionDecision::Reject,
        admitted: false,
        intent,
        conflicts: Vec::new(),
        constraints: Vec::new(),
        reason: Some(reason),
    }
}
