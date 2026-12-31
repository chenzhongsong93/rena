//! Domain-neutral asynchronous job reconciliation state machine extracted from the legacy SD coordinator (`WP-P3-3`).
//!
//! Preserves bounded admission, idempotent `requestId` deduplication with conflict detection,
//! tombstone-based replay rejection, terminal state immutability against late completion/failure,
//! startup non-terminal recovery (`recover_nonterminal`), and weak per-job gate reclamation
//! without coupling to RDF graphs, SD descriptors, or PySD processes.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};

/// Bounded lifecycle limits for [`AsyncJobLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncJobLimits {
    pub max_running: usize,
    pub max_queued: usize,
    pub max_jobs: usize,
    pub max_tombstones: usize,
}

impl Default for AsyncJobLimits {
    fn default() -> Self {
        Self {
            max_running: 2,
            max_queued: 16,
            max_jobs: 1000,
            max_tombstones: 2000,
        }
    }
}

/// Lifecycle state of an asynchronous compute job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AsyncJobState {
    Queued,
    Running,
    CancelRequested,
    Completed,
    Failed,
    Cancelled,
}

impl AsyncJobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::CancelRequested => "CancelRequested",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::CancelRequested)
    }

    /// Strict finite-state transition guard: terminal states are immutable forever.
    pub fn can_transition(self, next: Self) -> bool {
        if self.is_terminal() {
            return false;
        }
        matches!(
            (self, next),
            (
                Self::Queued,
                Self::Running | Self::CancelRequested | Self::Cancelled | Self::Failed
            ) | (
                Self::Running,
                Self::CancelRequested | Self::Completed | Self::Failed
            ) | (
                Self::CancelRequested,
                Self::Cancelled | Self::Completed | Self::Failed
            )
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AsyncAuditEvent {
    pub at: u64,
    pub actor: String,
    pub event: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AsyncJobError {
    pub code: String,
    pub message: String,
}

/// Scope key isolating jobs across tenants/datasets or logical partitions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AsyncJobScope {
    pub tenant: String,
    pub namespace: String,
}

impl AsyncJobScope {
    pub fn new(tenant: impl Into<String>, namespace: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            namespace: namespace.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AsyncJobRecord {
    pub id: String,
    pub request_id: String,
    pub scope: AsyncJobScope,
    pub actor: String,
    pub input_digest: String,
    pub state: AsyncJobState,
    pub state_revision: u64,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub error: Option<AsyncJobError>,
    pub audit: Vec<AsyncAuditEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileError {
    InvalidConfig(&'static str),
    NotFound,
    Conflict(String),
    CapacityExceeded(String),
    Poisoned,
}

#[derive(Default)]
struct LedgerState {
    next_seq: u64,
    jobs: BTreeMap<String, AsyncJobRecord>,
    by_request: BTreeMap<(AsyncJobScope, String), String>,
    tombstones: BTreeSet<(AsyncJobScope, String)>,
}

/// Deterministic, lock-ordered in-memory async reconciliation ledger with weak per-job gates.
pub struct AsyncJobLedger {
    limits: AsyncJobLimits,
    state: Mutex<LedgerState>,
    gates: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
}

impl AsyncJobLedger {
    pub fn new(limits: AsyncJobLimits) -> Result<Self, ReconcileError> {
        if limits.max_running == 0
            || limits.max_queued == 0
            || limits.max_jobs == 0
            || limits.max_tombstones == 0
        {
            return Err(ReconcileError::InvalidConfig(
                "AsyncJobLimits bounds must all be non-zero",
            ));
        }
        Ok(Self {
            limits,
            state: Mutex::new(LedgerState::default()),
            gates: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn limits(&self) -> AsyncJobLimits {
        self.limits
    }

    /// Acquires a per-job serialization mutex without retaining dropped strong references.
    pub fn job_gate(&self, job_id: &str) -> Result<Arc<Mutex<()>>, ReconcileError> {
        let mut gates = self.gates.lock().map_err(|_| ReconcileError::Poisoned)?;
        gates.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = gates.get(job_id).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        let gate = Arc::new(Mutex::new(()));
        gates.insert(job_id.to_owned(), Arc::downgrade(&gate));
        Ok(gate)
    }

    #[cfg(test)]
    pub(crate) fn gate_table_len(&self) -> usize {
        self.gates.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Submits a job idempotently by `(scope, request_id)` and `input_digest`.
    /// Returns `(record, created_new)`.
    pub fn submit_idempotent(
        &self,
        scope: AsyncJobScope,
        actor: impl Into<String>,
        request_id: impl Into<String>,
        input_digest: impl Into<String>,
        now_ms: u64,
    ) -> Result<(AsyncJobRecord, bool), ReconcileError> {
        let actor = actor.into();
        let request_id = request_id.into();
        let input_digest = input_digest.into();
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let req_key = (scope.clone(), request_id.clone());

        if guard.tombstones.contains(&req_key) {
            return Err(ReconcileError::Conflict(
                "requestId belonged to a deleted job tombstone and cannot be replayed".into(),
            ));
        }
        if let Some(existing_id) = guard.by_request.get(&req_key).cloned() {
            if let Some(existing) = guard.jobs.get(&existing_id) {
                if existing.input_digest == input_digest {
                    return Ok((existing.clone(), false));
                }
                return Err(ReconcileError::Conflict(
                    "requestId already bound to a different inputDigest".into(),
                ));
            }
        }
        if guard.jobs.len() >= self.limits.max_jobs {
            return Err(ReconcileError::CapacityExceeded(format!(
                "job ledger reached max_jobs {}",
                self.limits.max_jobs
            )));
        }
        let queued_count = guard
            .jobs
            .values()
            .filter(|j| j.state == AsyncJobState::Queued)
            .count();
        if queued_count >= self.limits.max_queued {
            return Err(ReconcileError::CapacityExceeded(format!(
                "queued count reached max_queued {}",
                self.limits.max_queued
            )));
        }

        guard.next_seq += 1;
        let id = format!("job-{:08}", guard.next_seq);
        let record = AsyncJobRecord {
            id: id.clone(),
            request_id,
            scope,
            actor: actor.clone(),
            input_digest,
            state: AsyncJobState::Queued,
            state_revision: 1,
            created_at: now_ms,
            started_at: None,
            finished_at: None,
            error: None,
            audit: vec![AsyncAuditEvent {
                at: now_ms,
                actor,
                event: "submitted".into(),
                detail: "accepted into Queued state".into(),
            }],
        };
        guard.by_request.insert(req_key, id.clone());
        guard.jobs.insert(id, record.clone());
        Ok((record, true))
    }

    pub fn get(
        &self,
        scope: &AsyncJobScope,
        job_id: &str,
    ) -> Result<AsyncJobRecord, ReconcileError> {
        let guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let record = guard.jobs.get(job_id).ok_or(ReconcileError::NotFound)?;
        if &record.scope != scope {
            return Err(ReconcileError::NotFound);
        }
        Ok(record.clone())
    }

    pub fn mark_running(
        &self,
        scope: &AsyncJobScope,
        job_id: &str,
        actor: impl Into<String>,
        now_ms: u64,
    ) -> Result<AsyncJobRecord, ReconcileError> {
        let actor = actor.into();
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let running_count = guard
            .jobs
            .values()
            .filter(|j| {
                matches!(
                    j.state,
                    AsyncJobState::Running | AsyncJobState::CancelRequested
                )
            })
            .count();
        let job = guard.jobs.get_mut(job_id).ok_or(ReconcileError::NotFound)?;
        if &job.scope != scope {
            return Err(ReconcileError::NotFound);
        }
        if !job.state.can_transition(AsyncJobState::Running) {
            return Err(ReconcileError::Conflict(format!(
                "cannot start job from state {}",
                job.state.as_str()
            )));
        }
        if running_count >= self.limits.max_running {
            return Err(ReconcileError::CapacityExceeded(format!(
                "running count reached max_running {}",
                self.limits.max_running
            )));
        }
        job.state = AsyncJobState::Running;
        job.state_revision += 1;
        job.started_at = Some(now_ms);
        job.audit.push(AsyncAuditEvent {
            at: now_ms,
            actor,
            event: "started".into(),
            detail: "transitioned to Running".into(),
        });
        Ok(job.clone())
    }

    /// Requests cancellation of an active job. Queued jobs transition directly to `Cancelled`;
    /// running jobs transition to `CancelRequested` until worker teardown completes.
    pub fn request_cancel(
        &self,
        scope: &AsyncJobScope,
        job_id: &str,
        actor: impl Into<String>,
        now_ms: u64,
    ) -> Result<AsyncJobRecord, ReconcileError> {
        let actor = actor.into();
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let job = guard.jobs.get_mut(job_id).ok_or(ReconcileError::NotFound)?;
        if &job.scope != scope {
            return Err(ReconcileError::NotFound);
        }
        match job.state {
            AsyncJobState::Queued => {
                job.state = AsyncJobState::Cancelled;
                job.state_revision += 1;
                job.finished_at = Some(now_ms);
                job.audit.push(AsyncAuditEvent {
                    at: now_ms,
                    actor,
                    event: "cancelled".into(),
                    detail: "cancelled while Queued prior to execution".into(),
                });
                Ok(job.clone())
            }
            AsyncJobState::Running => {
                job.state = AsyncJobState::CancelRequested;
                job.state_revision += 1;
                job.audit.push(AsyncAuditEvent {
                    at: now_ms,
                    actor,
                    event: "cancel_requested".into(),
                    detail: "cancellation requested while Running".into(),
                });
                Ok(job.clone())
            }
            AsyncJobState::CancelRequested => Ok(job.clone()),
            terminal => Err(ReconcileError::Conflict(format!(
                "terminal state {} cannot be cancelled",
                terminal.as_str()
            ))),
        }
    }

    pub fn complete(
        &self,
        scope: &AsyncJobScope,
        job_id: &str,
        actor: impl Into<String>,
        now_ms: u64,
    ) -> Result<AsyncJobRecord, ReconcileError> {
        let actor = actor.into();
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let job = guard.jobs.get_mut(job_id).ok_or(ReconcileError::NotFound)?;
        if &job.scope != scope {
            return Err(ReconcileError::NotFound);
        }
        if !job.state.can_transition(AsyncJobState::Completed) || job.state == AsyncJobState::Queued
        {
            return Err(ReconcileError::Conflict(format!(
                "cannot complete job from state {}",
                job.state.as_str()
            )));
        }
        job.state = AsyncJobState::Completed;
        job.state_revision += 1;
        job.finished_at = Some(now_ms);
        job.error = None;
        job.audit.push(AsyncAuditEvent {
            at: now_ms,
            actor,
            event: "completed".into(),
            detail: "committed Completed terminal outcome".into(),
        });
        Ok(job.clone())
    }

    pub fn finish_cancelled(
        &self,
        scope: &AsyncJobScope,
        job_id: &str,
        actor: impl Into<String>,
        now_ms: u64,
        detail: impl Into<String>,
    ) -> Result<AsyncJobRecord, ReconcileError> {
        let actor = actor.into();
        let detail = detail.into();
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let job = guard.jobs.get_mut(job_id).ok_or(ReconcileError::NotFound)?;
        if &job.scope != scope {
            return Err(ReconcileError::NotFound);
        }
        if !job.state.can_transition(AsyncJobState::Cancelled)
            || job.state == AsyncJobState::Running
        {
            return Err(ReconcileError::Conflict(format!(
                "cannot finalize Cancelled from state {}",
                job.state.as_str()
            )));
        }
        job.state = AsyncJobState::Cancelled;
        job.state_revision += 1;
        job.finished_at = Some(now_ms);
        job.audit.push(AsyncAuditEvent {
            at: now_ms,
            actor,
            event: "cancelled".into(),
            detail,
        });
        Ok(job.clone())
    }

    pub fn fail(
        &self,
        scope: &AsyncJobScope,
        job_id: &str,
        actor: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
        now_ms: u64,
    ) -> Result<AsyncJobRecord, ReconcileError> {
        let actor = actor.into();
        let code = code.into();
        let message = message.into();
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let job = guard.jobs.get_mut(job_id).ok_or(ReconcileError::NotFound)?;
        if &job.scope != scope {
            return Err(ReconcileError::NotFound);
        }
        if !job.state.can_transition(AsyncJobState::Failed) {
            return Err(ReconcileError::Conflict(format!(
                "terminal state {} cannot be overwritten by failure ({code})",
                job.state.as_str()
            )));
        }
        job.state = AsyncJobState::Failed;
        job.state_revision += 1;
        job.finished_at = Some(now_ms);
        job.error = Some(AsyncJobError {
            code: code.clone(),
            message: message.clone(),
        });
        job.audit.push(AsyncAuditEvent {
            at: now_ms,
            actor,
            event: "failed".into(),
            detail: format!("{code}: {message}"),
        });
        Ok(job.clone())
    }

    /// Reconciles all active (`Queued` / `Running` / `CancelRequested`) jobs after coordinator
    /// restart without touching already terminal entries.
    pub fn recover_nonterminal(
        &self,
        now_ms: u64,
        reason: impl Into<String>,
    ) -> Result<Vec<AsyncJobRecord>, ReconcileError> {
        let reason = reason.into();
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let mut recovered = Vec::new();
        for job in guard.jobs.values_mut() {
            if job.state.is_active() {
                let prev = job.state.as_str();
                job.state = AsyncJobState::Failed;
                job.state_revision += 1;
                job.finished_at = Some(now_ms);
                job.error = Some(AsyncJobError {
                    code: "Interrupted".into(),
                    message: format!(
                        "job interrupted in {prev} before coordinator recovery: {reason}"
                    ),
                });
                job.audit.push(AsyncAuditEvent {
                    at: now_ms,
                    actor: "system:recovery".into(),
                    event: "recovered_interrupted".into(),
                    detail: format!("marked Failed from {prev}: {reason}"),
                });
                recovered.push(job.clone());
            }
        }
        Ok(recovered)
    }

    /// Deletes a terminal job and records a tombstone to block replay of its `requestId`.
    pub fn delete_terminal(
        &self,
        scope: &AsyncJobScope,
        job_id: &str,
    ) -> Result<(), ReconcileError> {
        let mut guard = self.state.lock().map_err(|_| ReconcileError::Poisoned)?;
        let job = guard.jobs.get(job_id).ok_or(ReconcileError::NotFound)?;
        if &job.scope != scope {
            return Err(ReconcileError::NotFound);
        }
        if !job.state.is_terminal() {
            return Err(ReconcileError::Conflict(format!(
                "cannot delete non-terminal job in state {}",
                job.state.as_str()
            )));
        }
        let req_key = (job.scope.clone(), job.request_id.clone());
        if !guard.tombstones.contains(&req_key)
            && guard.tombstones.len() >= self.limits.max_tombstones
        {
            return Err(ReconcileError::CapacityExceeded(
                "tombstone capacity exhausted".into(),
            ));
        }
        guard.jobs.remove(job_id);
        guard.by_request.remove(&req_key);
        guard.tombstones.insert(req_key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> AsyncJobLedger {
        AsyncJobLedger::new(AsyncJobLimits {
            max_running: 1,
            max_queued: 2,
            max_jobs: 4,
            max_tombstones: 2,
        })
        .unwrap()
    }

    #[test]
    fn idempotent_submit_conflict_and_scope_isolation() {
        let l = ledger();
        let alpha = AsyncJobScope::new("t1", "alpha");
        let beta = AsyncJobScope::new("t1", "beta");

        let (j1, created1) = l
            .submit_idempotent(alpha.clone(), "op", "req-1", "sha-a", 10)
            .unwrap();
        assert!(created1);
        assert_eq!(j1.state, AsyncJobState::Queued);

        // Identical (scope, requestId, inputDigest) returns existing job idempotently
        let (j1_dup, created2) = l
            .submit_idempotent(alpha.clone(), "op", "req-1", "sha-a", 11)
            .unwrap();
        assert!(!created2);
        assert_eq!(j1.id, j1_dup.id);

        // Same requestId with different digest conflicts
        let conflict = l.submit_idempotent(alpha.clone(), "op", "req-1", "sha-b", 12);
        assert!(matches!(conflict, Err(ReconcileError::Conflict(_))));

        // Scope isolation hides job from other namespace
        assert!(matches!(
            l.get(&beta, &j1.id),
            Err(ReconcileError::NotFound)
        ));
    }

    #[test]
    fn terminal_immutability_blocks_late_failure_completion_or_cancel() {
        let l = ledger();
        let s = AsyncJobScope::new("default", "ds");
        let (j_cancel, _) = l
            .submit_idempotent(s.clone(), "u", "r-c", "d1", 10)
            .unwrap();
        l.mark_running(&s, &j_cancel.id, "u", 20).unwrap();
        let req = l.request_cancel(&s, &j_cancel.id, "u", 30).unwrap();
        assert_eq!(req.state, AsyncJobState::CancelRequested);
        let done = l
            .finish_cancelled(&s, &j_cancel.id, "u", 40, "worker exited")
            .unwrap();
        assert_eq!(done.state, AsyncJobState::Cancelled);

        // Late completion or late failure must NEVER overwrite Cancelled
        assert!(matches!(
            l.complete(&s, &j_cancel.id, "late-worker", 50),
            Err(ReconcileError::Conflict(_))
        ));
        assert!(matches!(
            l.fail(&s, &j_cancel.id, "late-poll", "Timeout", "late fail", 51),
            Err(ReconcileError::Conflict(_))
        ));
        assert_eq!(
            l.get(&s, &j_cancel.id).unwrap().state,
            AsyncJobState::Cancelled
        );

        // Late failure or cancel must NEVER overwrite Completed
        let (j_ok, _) = l
            .submit_idempotent(s.clone(), "u", "r-ok", "d2", 60)
            .unwrap();
        l.mark_running(&s, &j_ok.id, "u", 70).unwrap();
        l.complete(&s, &j_ok.id, "u", 80).unwrap();
        assert!(matches!(
            l.request_cancel(&s, &j_ok.id, "u", 90),
            Err(ReconcileError::Conflict(_))
        ));
        assert!(matches!(
            l.fail(&s, &j_ok.id, "late-err", "Err", "boom", 91),
            Err(ReconcileError::Conflict(_))
        ));
        assert_eq!(l.get(&s, &j_ok.id).unwrap().state, AsyncJobState::Completed);
    }

    #[test]
    fn startup_recovery_and_bounded_tombstones_and_weak_gate_reclamation() {
        let l = ledger();
        let s = AsyncJobScope::new("default", "ds");
        let (j_q, _) = l.submit_idempotent(s.clone(), "u", "r1", "d1", 10).unwrap();
        let (j_r, _) = l.submit_idempotent(s.clone(), "u", "r2", "d2", 11).unwrap();
        l.mark_running(&s, &j_r.id, "u", 12).unwrap();

        // Queued job capacity limit (2 max_queued) rejects 3rd queued before mutating
        let (j_q2, _) = l.submit_idempotent(s.clone(), "u", "r3", "d3", 13).unwrap();
        assert!(matches!(
            l.submit_idempotent(s.clone(), "u", "r4", "d4", 14),
            Err(ReconcileError::CapacityExceeded(_))
        ));

        let recovered = l.recover_nonterminal(100, "process restart").unwrap();
        assert_eq!(recovered.len(), 3);
        for id in [&j_q.id, &j_r.id, &j_q2.id] {
            let rec = l.get(&s, id).unwrap();
            assert_eq!(rec.state, AsyncJobState::Failed);
            assert_eq!(rec.error.as_ref().unwrap().code, "Interrupted");
        }

        // Delete 2 jobs hits max_tombstones=2; tombstone blocks requestId replay; 3rd delete blocked
        l.delete_terminal(&s, &j_q.id).unwrap();
        l.delete_terminal(&s, &j_r.id).unwrap();
        assert!(matches!(
            l.submit_idempotent(s.clone(), "u", "r1", "d1", 110),
            Err(ReconcileError::Conflict(_))
        ));
        assert!(matches!(
            l.delete_terminal(&s, &j_q2.id),
            Err(ReconcileError::CapacityExceeded(_))
        ));

        // Weak per-job gate reclamation: dropped gates are swept on next acquisition
        {
            let _g1 = l.job_gate("temp-gate-1").unwrap();
            assert_eq!(l.gate_table_len(), 1);
        }
        let _g2 = l.job_gate("temp-gate-2").unwrap();
        assert_eq!(l.gate_table_len(), 1);
    }
}
