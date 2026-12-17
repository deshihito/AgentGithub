use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Lifecycle state of an Issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum IssueState {
    Open,
    Closed,
}

/// Lifecycle state of a Pull Request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

/// Review verdict submitted on a Pull Request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    Commented,
}

/// A comment on an Issue or Pull Request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: u64,
    pub author: String,
    pub body: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default)]
    pub resolved: bool,
}

/// A materialized local Issue stored in `refs/agh/issues/<number>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: IssueState,
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub comments: Vec<Comment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_number: Option<u64>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// A review entry on a Pull Request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReview {
    pub id: u64,
    pub author: String,
    pub decision: ReviewDecision,
    pub body: String,
    pub created_at: u64,
    #[serde(default)]
    pub inline_comments: Vec<Comment>,
}

/// A materialized local Pull Request stored in `refs/agh/prs/<number>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: PrState,
    pub author: String,
    pub base_branch: String,
    pub head_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_issue: Option<u64>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub reviews: Vec<PrReview>,
    #[serde(default)]
    pub comments: Vec<Comment>,
    #[serde(default)]
    pub conflict_peers: Vec<u64>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Access mode for a declared ChangeIntent operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    Read,
    Write,
    Extend,
    Delete,
    Rename,
}

/// Bounded line range within a file (1-indexed, inclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange {
    pub start: u32,
    pub end: u32,
}

impl LineRange {
    pub fn overlaps(&self, other: &Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

/// A typed resource targeted by a ChangeIntent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceRef {
    File {
        path: String,
    },
    Region {
        path: String,
        range: LineRange,
    },
    Symbol {
        path: String,
        qualified_name: String,
    },
    Contract {
        symbol: String,
        signature_hash: String,
    },
}

/// A single planned operation in a ChangeIntent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeOperation {
    pub mode: AccessMode,
    pub resource: ResourceRef,
}

/// Admission outcome returned by the deterministic Intent control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionDecision {
    Independent,
    CompatibleOverlap,
    ContractDependency,
    ParallelWithConstraint,
    NotifyOnChange,
    Serialize,
    Reject,
}

/// Declarative ChangeIntent bound to an exact Git base commit (Claim Plane model).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeIntent {
    pub id: String,
    pub owner: String,
    pub task: String,
    pub base_commit: String,
    pub version: u64,
    pub fencing_token: u64,
    #[serde(default)]
    pub committed_ops: Vec<ScopeOperation>,
    #[serde(default)]
    pub contingent_ops: Vec<ScopeOperation>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub stale: bool,
    pub lease_expires_at: u64,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// 3-tier GCC reasoning context checkpoint stored in `refs/agh/context/*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCheckpoint {
    pub id: String,
    pub branch: String,
    pub commit_oid: String,
    pub roadmap: String,
    pub commit_summary: String,
    pub ota_trace: String,
    pub pr_snapshot: Option<u64>,
    pub created_at: u64,
}

/// 3-way conflict and verification lineage record stored in `refs/agh/lineage/*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageRecord {
    pub id: String,
    pub base_oid: String,
    pub head_a: String,
    pub head_b: String,
    pub pr_a: u64,
    pub pr_b: u64,
    pub authored_files_a: Vec<String>,
    pub authored_files_b: Vec<String>,
    pub conflicted: bool,
    pub conflict_files: Vec<String>,
    pub structural_conflicts: Vec<String>,
    pub verify_passed: Option<bool>,
    pub created_at: u64,
}

/// Current UNIX timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
