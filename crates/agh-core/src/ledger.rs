//! Git-object ledger engine (`refs/agh/*`) and append-only event-sourcing layer.
//!
//! Persists Issues, Pull Requests, Comments, Reviews, and monotonic counters directly
//! into the Git content-addressable object store under `refs/agh/*` without touching
//! the working tree, index, or user branches (`git status`, `git log`, `git branch`
//! remain completely clean).

use crate::error::{AghError, Result};
use crate::git_exec::GitRepo;
use crate::types::{
    Comment, Issue, IssueState, PrReview, PrState, PullRequest, ReviewDecision, now_unix_secs,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Ref namespace prefix for Issues (`refs/agh/issues/<number>`).
pub const REF_ISSUES_PREFIX: &str = "refs/agh/issues/";

/// Ref namespace prefix for Pull Requests (`refs/agh/prs/<number>`).
pub const REF_PRS_PREFIX: &str = "refs/agh/prs/";

/// Ref storing monotonic sequence counters (`refs/agh/meta/counters`).
pub const REF_COUNTERS: &str = "refs/agh/meta/counters";

/// Blob filename stored in each event commit tree.
pub const EVENT_BLOB_NAME: &str = "event.json";

/// Blob filename stored in each counter commit tree.
pub const COUNTERS_BLOB_NAME: &str = "counters.json";

/// Lock file name inside `.git/agh/` used with `fd_lock::RwLock`.
pub const LOCK_FILE_NAME: &str = "ledger.lock";

/// Monotonic counters persisted at `refs/agh/meta/counters`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    #[serde(default)]
    pub last_issue_number: u64,
    #[serde(default)]
    pub last_pr_number: u64,
    #[serde(default)]
    pub last_comment_id: u64,
    #[serde(default)]
    pub last_review_id: u64,
}

/// Append-only event recorded on an Issue commit chain (`refs/agh/issues/<number>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IssueEvent {
    Created {
        number: u64,
        title: String,
        body: String,
        author: String,
        #[serde(default)]
        labels: Vec<String>,
        #[serde(default)]
        assignees: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upstream_number: Option<u64>,
        created_at: u64,
    },
    Edited {
        actor: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        labels: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assignees: Option<Vec<String>>,
        updated_at: u64,
    },
    Commented {
        comment: Comment,
    },
    StateChanged {
        actor: String,
        state: IssueState,
        updated_at: u64,
    },
}

/// Append-only event recorded on a Pull Request commit chain (`refs/agh/prs/<number>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PrEvent {
    Created {
        number: u64,
        title: String,
        body: String,
        author: String,
        base_branch: String,
        head_branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_oid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_oid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        linked_issue: Option<u64>,
        #[serde(default)]
        labels: Vec<String>,
        created_at: u64,
    },
    Commented {
        comment: Comment,
    },
    Reviewed {
        review: PrReview,
    },
    StateChanged {
        actor: String,
        state: PrState,
        updated_at: u64,
    },
    ConflictPeersUpdated {
        actor: String,
        conflict_peers: Vec<u64>,
        updated_at: u64,
    },
}

/// Parameters for creating a new Issue.
#[derive(Debug, Clone, Default)]
pub struct CreateIssueInput {
    pub title: String,
    pub body: String,
    pub author: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub upstream_number: Option<u64>,
}

/// Parameters for editing an existing Issue.
#[derive(Debug, Clone, Default)]
pub struct EditIssueInput {
    pub actor: String,
    pub title: Option<String>,
    pub body: Option<String>,
    pub labels: Option<Vec<String>>,
    pub assignees: Option<Vec<String>>,
}

/// Parameters for adding a comment to an Issue or Pull Request.
#[derive(Debug, Clone, Default)]
pub struct AddCommentInput {
    pub author: String,
    pub body: String,
    pub path: Option<String>,
    pub line: Option<u32>,
}

/// Parameters for creating a new Pull Request.
#[derive(Debug, Clone, Default)]
pub struct CreatePrInput {
    pub title: String,
    pub body: String,
    pub author: String,
    pub base_branch: String,
    pub head_branch: String,
    pub base_oid: Option<String>,
    pub head_oid: Option<String>,
    pub worktree_path: Option<String>,
    pub linked_issue: Option<u64>,
    pub labels: Vec<String>,
}

/// Parameters for submitting a Pull Request review.
#[derive(Debug, Clone)]
pub struct AddReviewInput {
    pub author: String,
    pub decision: ReviewDecision,
    pub body: String,
    pub inline_comments: Vec<AddCommentInput>,
}

/// Git-object ledger engine backed by `refs/agh/*`.
#[derive(Debug, Clone)]
pub struct Ledger {
    repo: GitRepo,
}

impl Ledger {
    /// Construct a new `Ledger` backed by the given `GitRepo`.
    pub fn new(repo: GitRepo) -> Self {
        Self { repo }
    }

    /// Access the underlying `GitRepo`.
    pub fn repo(&self) -> &GitRepo {
        &self.repo
    }

    /// Return the ref name for a given Issue number.
    pub fn issue_ref(number: u64) -> String {
        format!("{REF_ISSUES_PREFIX}{number}")
    }

    /// Return the ref name for a given Pull Request number.
    pub fn pr_ref(number: u64) -> String {
        format!("{REF_PRS_PREFIX}{number}")
    }

    /// Read the current monotonic counters from `refs/agh/meta/counters`.
    pub fn counters(&self) -> Result<Counters> {
        let Some(oid) = self.repo.rev_parse_opt(REF_COUNTERS) else {
            return Ok(Counters::default());
        };
        let bytes = self.repo.cat_file(&format!("{oid}:{COUNTERS_BLOB_NAME}"))?;
        let counters: Counters = serde_json::from_slice(&bytes)?;
        Ok(counters)
    }

    // -------------------------------------------------------------------------
    // Issue operations
    // -------------------------------------------------------------------------

    /// Create a new Issue with a monotonically allocated number.
    pub fn create_issue(&self, input: CreateIssueInput) -> Result<Issue> {
        if input.title.trim().is_empty() {
            return Err(AghError::InvalidArgument(
                "issue title must not be empty".to_string(),
            ));
        }
        let author = normalize_actor(&input.author);

        self.with_write_lock(|| {
            let number = self.next_counters_locked(&author, |c| {
                c.last_issue_number += 1;
                c.last_issue_number
            })?;

            let now = now_unix_secs();
            let event = IssueEvent::Created {
                number,
                title: input.title,
                body: input.body,
                author: author.clone(),
                labels: input.labels,
                assignees: input.assignees,
                upstream_number: input.upstream_number,
                created_at: now,
            };

            let ref_name = Self::issue_ref(number);
            let message = format_commit_message(
                &format!("issue #{number}: created by {author}"),
                "issue.created",
                &author,
                issue_state_str(IssueState::Open),
                &format!("issue/{number}"),
            );
            self.append_event_locked(&ref_name, None, &event, &message)?;

            materialize_issue(std::slice::from_ref(&event))
        })
    }

    /// Materialize an Issue by number from its event commit chain.
    pub fn get_issue(&self, number: u64) -> Result<Issue> {
        let events = self.issue_events(number)?;
        materialize_issue(&events)
    }

    /// Return the full chronological list of events for an Issue.
    pub fn issue_events(&self, number: u64) -> Result<Vec<IssueEvent>> {
        let ref_name = Self::issue_ref(number);
        let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
            return Err(AghError::NotFound {
                kind: "issue".to_string(),
                id: number.to_string(),
            });
        };
        self.read_event_chain(&tip_oid)
    }

    /// List all Issues, optionally filtered by state, sorted by Issue number ascending.
    pub fn list_issues(&self, state_filter: Option<IssueState>) -> Result<Vec<Issue>> {
        let refs = self.repo.list_refs(REF_ISSUES_PREFIX)?;
        let mut numbers: Vec<u64> = refs
            .into_iter()
            .filter_map(|(name, _)| name.strip_prefix(REF_ISSUES_PREFIX)?.parse::<u64>().ok())
            .collect();
        numbers.sort_unstable();

        let mut issues = Vec::with_capacity(numbers.len());
        for number in numbers {
            let issue = self.get_issue(number)?;
            if state_filter.is_none_or(|state| issue.state == state) {
                issues.push(issue);
            }
        }
        Ok(issues)
    }

    /// Append a comment to an existing Issue.
    pub fn add_issue_comment(&self, number: u64, input: AddCommentInput) -> Result<Issue> {
        if input.body.trim().is_empty() {
            return Err(AghError::InvalidArgument(
                "comment body must not be empty".to_string(),
            ));
        }
        let author = normalize_actor(&input.author);

        self.with_write_lock(|| {
            let ref_name = Self::issue_ref(number);
            let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
                return Err(AghError::NotFound {
                    kind: "issue".to_string(),
                    id: number.to_string(),
                });
            };
            let mut events: Vec<IssueEvent> = self.read_event_chain(&tip_oid)?;
            let current = materialize_issue(&events)?;

            let comment_id = self.next_counters_locked(&author, |c| {
                c.last_comment_id += 1;
                c.last_comment_id
            })?;

            let event = IssueEvent::Commented {
                comment: Comment {
                    id: comment_id,
                    author: author.clone(),
                    body: input.body,
                    created_at: now_unix_secs(),
                    path: input.path,
                    line: input.line,
                    resolved: false,
                },
            };

            let message = format_commit_message(
                &format!("issue #{number}: comment #{comment_id} by {author}"),
                "issue.commented",
                &author,
                issue_state_str(current.state),
                &format!("issue/{number}"),
            );
            self.append_event_locked(&ref_name, Some(&tip_oid), &event, &message)?;

            events.push(event);
            materialize_issue(&events)
        })
    }

    /// Edit mutable fields (title, body, labels, assignees) of an existing Issue.
    pub fn edit_issue(&self, number: u64, input: EditIssueInput) -> Result<Issue> {
        if let Some(ref title) = input.title
            && title.trim().is_empty()
        {
            return Err(AghError::InvalidArgument(
                "issue title must not be empty".to_string(),
            ));
        }
        let actor = normalize_actor(&input.actor);

        self.with_write_lock(|| {
            let ref_name = Self::issue_ref(number);
            let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
                return Err(AghError::NotFound {
                    kind: "issue".to_string(),
                    id: number.to_string(),
                });
            };
            let mut events: Vec<IssueEvent> = self.read_event_chain(&tip_oid)?;
            let current = materialize_issue(&events)?;

            let event = IssueEvent::Edited {
                actor: actor.clone(),
                title: input.title,
                body: input.body,
                labels: input.labels,
                assignees: input.assignees,
                updated_at: now_unix_secs(),
            };

            let message = format_commit_message(
                &format!("issue #{number}: edited by {actor}"),
                "issue.edited",
                &actor,
                issue_state_str(current.state),
                &format!("issue/{number}"),
            );
            self.append_event_locked(&ref_name, Some(&tip_oid), &event, &message)?;

            events.push(event);
            materialize_issue(&events)
        })
    }

    /// Transition an Issue's lifecycle state (`Open` / `Closed`).
    pub fn set_issue_state(
        &self,
        number: u64,
        state: IssueState,
        actor: impl Into<String>,
    ) -> Result<Issue> {
        let actor = normalize_actor(&actor.into());

        self.with_write_lock(|| {
            let ref_name = Self::issue_ref(number);
            let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
                return Err(AghError::NotFound {
                    kind: "issue".to_string(),
                    id: number.to_string(),
                });
            };
            let mut events: Vec<IssueEvent> = self.read_event_chain(&tip_oid)?;

            let event = IssueEvent::StateChanged {
                actor: actor.clone(),
                state,
                updated_at: now_unix_secs(),
            };

            let state_str = issue_state_str(state);
            let message = format_commit_message(
                &format!("issue #{number}: state -> {state_str} by {actor}"),
                "issue.state_changed",
                &actor,
                state_str,
                &format!("issue/{number}"),
            );
            self.append_event_locked(&ref_name, Some(&tip_oid), &event, &message)?;

            events.push(event);
            materialize_issue(&events)
        })
    }

    // -------------------------------------------------------------------------
    // Pull Request operations
    // -------------------------------------------------------------------------

    /// Create a new Pull Request with a monotonically allocated number.
    pub fn create_pr(&self, input: CreatePrInput) -> Result<PullRequest> {
        if input.title.trim().is_empty() {
            return Err(AghError::InvalidArgument(
                "pull request title must not be empty".to_string(),
            ));
        }
        if input.base_branch.trim().is_empty() || input.head_branch.trim().is_empty() {
            return Err(AghError::InvalidArgument(
                "base_branch and head_branch must not be empty".to_string(),
            ));
        }
        let author = normalize_actor(&input.author);

        self.with_write_lock(|| {
            let number = self.next_counters_locked(&author, |c| {
                c.last_pr_number += 1;
                c.last_pr_number
            })?;

            let now = now_unix_secs();
            let event = PrEvent::Created {
                number,
                title: input.title,
                body: input.body,
                author: author.clone(),
                base_branch: input.base_branch,
                head_branch: input.head_branch,
                base_oid: input.base_oid,
                head_oid: input.head_oid,
                worktree_path: input.worktree_path,
                linked_issue: input.linked_issue,
                labels: input.labels,
                created_at: now,
            };

            let ref_name = Self::pr_ref(number);
            let message = format_commit_message(
                &format!("pr #{number}: created by {author}"),
                "pr.created",
                &author,
                pr_state_str(PrState::Open),
                &format!("pr/{number}"),
            );
            self.append_event_locked(&ref_name, None, &event, &message)?;

            materialize_pr(std::slice::from_ref(&event))
        })
    }

    /// Materialize a Pull Request by number from its event commit chain.
    pub fn get_pr(&self, number: u64) -> Result<PullRequest> {
        let events = self.pr_events(number)?;
        materialize_pr(&events)
    }

    /// Return the full chronological list of events for a Pull Request.
    pub fn pr_events(&self, number: u64) -> Result<Vec<PrEvent>> {
        let ref_name = Self::pr_ref(number);
        let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
            return Err(AghError::NotFound {
                kind: "pr".to_string(),
                id: number.to_string(),
            });
        };
        self.read_event_chain(&tip_oid)
    }

    /// List all Pull Requests, optionally filtered by state, sorted by PR number ascending.
    pub fn list_prs(&self, state_filter: Option<PrState>) -> Result<Vec<PullRequest>> {
        let refs = self.repo.list_refs(REF_PRS_PREFIX)?;
        let mut numbers: Vec<u64> = refs
            .into_iter()
            .filter_map(|(name, _)| name.strip_prefix(REF_PRS_PREFIX)?.parse::<u64>().ok())
            .collect();
        numbers.sort_unstable();

        let mut prs = Vec::with_capacity(numbers.len());
        for number in numbers {
            let pr = self.get_pr(number)?;
            if state_filter.is_none_or(|state| pr.state == state) {
                prs.push(pr);
            }
        }
        Ok(prs)
    }

    /// Append a review (with optional inline comments) to an existing Pull Request.
    pub fn add_pr_review(&self, number: u64, input: AddReviewInput) -> Result<PullRequest> {
        let author = normalize_actor(&input.author);

        self.with_write_lock(|| {
            let ref_name = Self::pr_ref(number);
            let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
                return Err(AghError::NotFound {
                    kind: "pr".to_string(),
                    id: number.to_string(),
                });
            };
            let mut events: Vec<PrEvent> = self.read_event_chain(&tip_oid)?;
            let current = materialize_pr(&events)?;

            let inline_count = input.inline_comments.len() as u64;
            let (review_id, first_comment_id) = self.next_counters_locked(&author, |c| {
                c.last_review_id += 1;
                let rid = c.last_review_id;
                let first_cid = c.last_comment_id + 1;
                c.last_comment_id += inline_count;
                (rid, first_cid)
            })?;

            let now = now_unix_secs();
            let inline_comments = input
                .inline_comments
                .into_iter()
                .enumerate()
                .map(|(idx, c)| Comment {
                    id: first_comment_id + idx as u64,
                    author: if c.author.trim().is_empty() {
                        author.clone()
                    } else {
                        c.author
                    },
                    body: c.body,
                    created_at: now,
                    path: c.path,
                    line: c.line,
                    resolved: false,
                })
                .collect();

            let event = PrEvent::Reviewed {
                review: PrReview {
                    id: review_id,
                    author: author.clone(),
                    decision: input.decision,
                    body: input.body,
                    created_at: now,
                    inline_comments,
                },
            };

            let message = format_commit_message(
                &format!("pr #{number}: review #{review_id} by {author}"),
                "pr.reviewed",
                &author,
                pr_state_str(current.state),
                &format!("pr/{number}"),
            );
            self.append_event_locked(&ref_name, Some(&tip_oid), &event, &message)?;

            events.push(event);
            materialize_pr(&events)
        })
    }

    /// Append a comment to an existing Pull Request.
    pub fn add_pr_comment(&self, number: u64, input: AddCommentInput) -> Result<PullRequest> {
        if input.body.trim().is_empty() {
            return Err(AghError::InvalidArgument(
                "comment body must not be empty".to_string(),
            ));
        }
        let author = normalize_actor(&input.author);

        self.with_write_lock(|| {
            let ref_name = Self::pr_ref(number);
            let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
                return Err(AghError::NotFound {
                    kind: "pr".to_string(),
                    id: number.to_string(),
                });
            };
            let mut events: Vec<PrEvent> = self.read_event_chain(&tip_oid)?;
            let current = materialize_pr(&events)?;

            let comment_id = self.next_counters_locked(&author, |c| {
                c.last_comment_id += 1;
                c.last_comment_id
            })?;

            let event = PrEvent::Commented {
                comment: Comment {
                    id: comment_id,
                    author: author.clone(),
                    body: input.body,
                    created_at: now_unix_secs(),
                    path: input.path,
                    line: input.line,
                    resolved: false,
                },
            };

            let message = format_commit_message(
                &format!("pr #{number}: comment #{comment_id} by {author}"),
                "pr.commented",
                &author,
                pr_state_str(current.state),
                &format!("pr/{number}"),
            );
            self.append_event_locked(&ref_name, Some(&tip_oid), &event, &message)?;

            events.push(event);
            materialize_pr(&events)
        })
    }

    /// Transition a Pull Request's lifecycle state (`Open` / `Merged` / `Closed`).
    pub fn set_pr_state(
        &self,
        number: u64,
        state: PrState,
        actor: impl Into<String>,
    ) -> Result<PullRequest> {
        let actor = normalize_actor(&actor.into());

        self.with_write_lock(|| {
            let ref_name = Self::pr_ref(number);
            let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
                return Err(AghError::NotFound {
                    kind: "pr".to_string(),
                    id: number.to_string(),
                });
            };
            let mut events: Vec<PrEvent> = self.read_event_chain(&tip_oid)?;

            let event = PrEvent::StateChanged {
                actor: actor.clone(),
                state,
                updated_at: now_unix_secs(),
            };

            let state_str = pr_state_str(state);
            let message = format_commit_message(
                &format!("pr #{number}: state -> {state_str} by {actor}"),
                "pr.state_changed",
                &actor,
                state_str,
                &format!("pr/{number}"),
            );
            self.append_event_locked(&ref_name, Some(&tip_oid), &event, &message)?;

            events.push(event);
            materialize_pr(&events)
        })
    }

    /// Update the set of conflicting peer PR numbers for a Pull Request.
    pub fn set_pr_conflict_peers(
        &self,
        number: u64,
        mut conflict_peers: Vec<u64>,
        actor: impl Into<String>,
    ) -> Result<PullRequest> {
        let actor = normalize_actor(&actor.into());
        conflict_peers.retain(|&peer| peer != number);
        conflict_peers.sort_unstable();
        conflict_peers.dedup();

        self.with_write_lock(|| {
            let ref_name = Self::pr_ref(number);
            let Some(tip_oid) = self.repo.rev_parse_opt(&ref_name) else {
                return Err(AghError::NotFound {
                    kind: "pr".to_string(),
                    id: number.to_string(),
                });
            };
            let mut events: Vec<PrEvent> = self.read_event_chain(&tip_oid)?;
            let current = materialize_pr(&events)?;

            let event = PrEvent::ConflictPeersUpdated {
                actor: actor.clone(),
                conflict_peers,
                updated_at: now_unix_secs(),
            };

            let message = format_commit_message(
                &format!("pr #{number}: conflict peers updated by {actor}"),
                "pr.conflict_peers_updated",
                &actor,
                pr_state_str(current.state),
                &format!("pr/{number}"),
            );
            self.append_event_locked(&ref_name, Some(&tip_oid), &event, &message)?;

            events.push(event);
            materialize_pr(&events)
        })
    }

    // -------------------------------------------------------------------------
    // Internal locking, counter persistence, and Git plumbing helpers
    // -------------------------------------------------------------------------

    /// Execute `f` while holding both an in-process per-repo mutex and an OS-level
    /// exclusive `fd_lock::RwLock` on `.git/agh/ledger.lock`.
    fn with_write_lock<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce() -> Result<T>,
    {
        let agh_dir = self.repo.agh_dir();
        std::fs::create_dir_all(&agh_dir)?;

        let canonical_dir = std::fs::canonicalize(&agh_dir).unwrap_or_else(|_| agh_dir.clone());
        let lock_key = canonical_dir.join(LOCK_FILE_NAME);
        let lock_path = agh_dir.join(LOCK_FILE_NAME);

        let proc_mutex = process_lock_for(&lock_key);
        let _proc_guard = proc_mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        let mut rw_lock = fd_lock::RwLock::new(file);
        let _fd_guard = rw_lock.write()?;

        f()
    }

    /// Atomically mutate and persist `refs/agh/meta/counters` while holding the write lock.
    fn next_counters_locked<T, F>(&self, actor: &str, update: F) -> Result<T>
    where
        F: FnOnce(&mut Counters) -> T,
    {
        let old_oid = self.repo.rev_parse_opt(REF_COUNTERS);
        let mut counters = match old_oid.as_deref() {
            Some(oid) => {
                let bytes = self.repo.cat_file(&format!("{oid}:{COUNTERS_BLOB_NAME}"))?;
                serde_json::from_slice(&bytes)?
            }
            None => Counters::default(),
        };

        let result = update(&mut counters);

        let payload = serde_json::to_vec_pretty(&counters)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self
            .repo
            .write_single_file_tree(COUNTERS_BLOB_NAME, &blob_oid)?;
        let message = format_commit_message(
            "meta/counters: advance sequence",
            "counter.advance",
            actor,
            "ACTIVE",
            "meta/counters",
        );
        let commit_oid = self
            .repo
            .commit_tree(&tree_oid, old_oid.as_deref(), &message)?;
        let cas_old = old_oid.as_deref().unwrap_or("");
        self.repo
            .update_ref(REF_COUNTERS, &commit_oid, Some(cas_old))?;

        Ok(result)
    }

    /// Serialize an event as a Git blob, build a single-file tree + commit with trailers,
    /// and CAS-update `ref_name`.
    fn append_event_locked<E: Serialize>(
        &self,
        ref_name: &str,
        parent_oid: Option<&str>,
        event: &E,
        commit_message: &str,
    ) -> Result<String> {
        let payload = serde_json::to_vec_pretty(event)?;
        let blob_oid = self.repo.write_blob(&payload)?;
        let tree_oid = self
            .repo
            .write_single_file_tree(EVENT_BLOB_NAME, &blob_oid)?;
        let commit_oid = self
            .repo
            .commit_tree(&tree_oid, parent_oid, commit_message)?;
        let cas_old = parent_oid.unwrap_or("");
        self.repo.update_ref(ref_name, &commit_oid, Some(cas_old))?;
        Ok(commit_oid)
    }

    /// Walk a commit chain from root to `tip_oid` and deserialize each `event.json` blob.
    fn read_event_chain<E: for<'de> Deserialize<'de>>(&self, tip_oid: &str) -> Result<Vec<E>> {
        let rev_list = self.repo.run(&["rev-list", "--reverse", tip_oid])?;
        let mut events = Vec::new();
        for oid in rev_list.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let bytes = self.repo.cat_file(&format!("{oid}:{EVENT_BLOB_NAME}"))?;
            let event: E = serde_json::from_slice(&bytes)?;
            events.push(event);
        }
        Ok(events)
    }
}

fn process_lock_for(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        guard
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn normalize_actor(actor: &str) -> String {
    let trimmed = actor.trim();
    if trimmed.is_empty() {
        "anonymous".to_string()
    } else {
        trimmed.to_string()
    }
}

fn issue_state_str(state: IssueState) -> &'static str {
    match state {
        IssueState::Open => "OPEN",
        IssueState::Closed => "CLOSED",
    }
}

fn pr_state_str(state: PrState) -> &'static str {
    match state {
        PrState::Open => "OPEN",
        PrState::Merged => "MERGED",
        PrState::Closed => "CLOSED",
    }
}

fn format_commit_message(
    subject: &str,
    event: &str,
    actor: &str,
    state: &str,
    entity: &str,
) -> String {
    format!(
        "{subject}\n\nAgh-Event: {event}\nAgh-Actor: {actor}\nAgh-State: {state}\nAgh-Entity: {entity}\n"
    )
}

fn materialize_issue(events: &[IssueEvent]) -> Result<Issue> {
    let Some(IssueEvent::Created {
        number,
        title,
        body,
        author,
        labels,
        assignees,
        upstream_number,
        created_at,
    }) = events.first()
    else {
        return Err(AghError::Storage(
            "issue event stream must begin with a Created event".to_string(),
        ));
    };

    let mut issue = Issue {
        number: *number,
        title: title.clone(),
        body: body.clone(),
        state: IssueState::Open,
        author: author.clone(),
        labels: labels.clone(),
        assignees: assignees.clone(),
        comments: Vec::new(),
        upstream_number: *upstream_number,
        created_at: *created_at,
        updated_at: *created_at,
    };

    for event in &events[1..] {
        match event {
            IssueEvent::Created { .. } => {
                return Err(AghError::Storage(format!(
                    "duplicate Created event in issue #{}",
                    issue.number
                )));
            }
            IssueEvent::Edited {
                title,
                body,
                labels,
                assignees,
                updated_at,
                ..
            } => {
                if let Some(t) = title {
                    issue.title = t.clone();
                }
                if let Some(b) = body {
                    issue.body = b.clone();
                }
                if let Some(l) = labels {
                    issue.labels = l.clone();
                }
                if let Some(a) = assignees {
                    issue.assignees = a.clone();
                }
                issue.updated_at = (*updated_at).max(issue.updated_at);
            }
            IssueEvent::Commented { comment } => {
                issue.updated_at = comment.created_at.max(issue.updated_at);
                issue.comments.push(comment.clone());
            }
            IssueEvent::StateChanged {
                state, updated_at, ..
            } => {
                issue.state = *state;
                issue.updated_at = (*updated_at).max(issue.updated_at);
            }
        }
    }

    Ok(issue)
}

fn materialize_pr(events: &[PrEvent]) -> Result<PullRequest> {
    let Some(PrEvent::Created {
        number,
        title,
        body,
        author,
        base_branch,
        head_branch,
        base_oid,
        head_oid,
        worktree_path,
        linked_issue,
        labels,
        created_at,
    }) = events.first()
    else {
        return Err(AghError::Storage(
            "pull request event stream must begin with a Created event".to_string(),
        ));
    };

    let mut pr = PullRequest {
        number: *number,
        title: title.clone(),
        body: body.clone(),
        state: PrState::Open,
        author: author.clone(),
        base_branch: base_branch.clone(),
        head_branch: head_branch.clone(),
        base_oid: base_oid.clone(),
        head_oid: head_oid.clone(),
        worktree_path: worktree_path.clone(),
        linked_issue: *linked_issue,
        labels: labels.clone(),
        reviews: Vec::new(),
        comments: Vec::new(),
        conflict_peers: Vec::new(),
        created_at: *created_at,
        updated_at: *created_at,
    };

    for event in &events[1..] {
        match event {
            PrEvent::Created { .. } => {
                return Err(AghError::Storage(format!(
                    "duplicate Created event in pr #{}",
                    pr.number
                )));
            }
            PrEvent::Commented { comment } => {
                pr.updated_at = comment.created_at.max(pr.updated_at);
                pr.comments.push(comment.clone());
            }
            PrEvent::Reviewed { review } => {
                pr.updated_at = review.created_at.max(pr.updated_at);
                pr.reviews.push(review.clone());
            }
            PrEvent::StateChanged {
                state, updated_at, ..
            } => {
                pr.state = *state;
                pr.updated_at = (*updated_at).max(pr.updated_at);
            }
            PrEvent::ConflictPeersUpdated {
                conflict_peers,
                updated_at,
                ..
            } => {
                pr.conflict_peers = conflict_peers.clone();
                pr.updated_at = (*updated_at).max(pr.updated_at);
            }
        }
    }

    Ok(pr)
}
