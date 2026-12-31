use crate::canonize::{
    BranchLineageInfo, CanonizeStrategy, IntentRecord, RevertReceipt, WorldCommitEnvelope,
};
use crate::error::{SpiError, SpiResult};
use crate::mechanism::{
    ActionInvocation, ActionSchema, FlowTemplate, GroundedAction, MechanismBundle, MechanismPatch,
    PatchValidationReport, ThresholdRule,
};
use crate::model::{
    ActionConsequencePreview, ActorId, ActorView, BranchId, CommitReceipt, CommittedEvent,
    CompiledDynamics, ConditionExpr, ContinuousSnapshot, GoalSpec, HeadDigest, IntegrationBudget,
    IntegrationSegment, PlanSearchResult, PolicyDecision, PrefixMap, SearchBudget, StepContext,
    StepReceiptMeta, StockKey, ThresholdState, TippingPoint, WorldDelta, WorldId,
};
use crate::observability::WriteGate;
use crate::reader::{BranchReplayLog, ReaderView};
use crate::truth::{CognitionAssertion, CognitionDelta, Truth4};
use rena_rdf::term::{Quad, Term};
use std::collections::BTreeMap;

/// Read-only world snapshot abstraction across memory and RDF storage plugins.
pub trait WorldView: Send + Sync {
    fn world_id(&self) -> &WorldId;
    fn branch_id(&self) -> &BranchId;
    fn head_digest(&self) -> &HeadDigest;
    fn current_time(&self) -> f64;
    fn prefixes(&self) -> &PrefixMap;
    fn mechanisms(&self) -> Option<&MechanismBundle>;
    /// Returns a shared handle to the immutable mechanism bundle for O(1) reuse (`DEC-005`).
    fn mechanisms_arc(&self) -> Option<std::sync::Arc<MechanismBundle>> {
        self.mechanisms().cloned().map(std::sync::Arc::new)
    }
    /// Returns the precomputed 32-byte canonical schema digest when available (`DEC-005`).
    fn schema_digest(&self) -> Option<[u8; 32]> {
        None
    }
    fn state_quads(&self) -> Vec<Quad>;
    /// Visits each triple/quad in `:state` without forcing a full vector clone when backed by an indexed view.
    fn visit_state_quads(&self, f: &mut dyn FnMut(&Quad)) {
        for q in self.state_quads() {
            f(&q);
        }
    }
    /// Returns branch `:schema` non-prefix quads when available (`WP-P2-2a`).
    fn schema_quads(&self) -> Vec<Quad> {
        Vec::new()
    }
    /// Returns active dynamic write-provenance `:gates` (`WP-P2-2a`).
    fn write_gates(&self) -> Vec<WriteGate> {
        Vec::new()
    }
    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String>;
    fn object_values(&self, subject_iri: &str, predicate_iri: &str) -> Vec<Term>;
    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion>;
    fn events(&self) -> Vec<CommittedEvent>;
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState>;
    fn continuous_snapshot(&self, tracked: &[StockKey]) -> ContinuousSnapshot;
}

/// Isolated mutable scratch workspace cloned/forked for speculative search or validation.
pub trait ScratchWorld: Send + Sync {
    fn view(&self) -> &dyn WorldView;
    fn apply_delta(&mut self, delta: &WorldDelta) -> SpiResult<()>;
    fn staged_delta(&self) -> &WorldDelta;
    fn clone_box(&self) -> Box<dyn ScratchWorld>;
}

/// 1. World storage and branch management SPI (K8s CSI / etcd analogue).
pub trait WorldStore: Send + Sync {
    fn snapshot(&self, world: &WorldId, branch: &BranchId) -> SpiResult<Box<dyn WorldView>>;
    fn fork_scratch(&self, view: &dyn WorldView) -> SpiResult<Box<dyn ScratchWorld>>;
    fn fork_branch(
        &self,
        world: &WorldId,
        from_branch: &BranchId,
        new_branch: &BranchId,
    ) -> SpiResult<HeadDigest>;
    fn commit_cas(
        &self,
        expected_head: &HeadDigest,
        delta: &WorldDelta,
        receipt_meta: &StepReceiptMeta,
    ) -> SpiResult<CommitReceipt>;

    fn branch_lineage(&self, _world: &WorldId, _branch: &BranchId) -> SpiResult<BranchLineageInfo> {
        Err(SpiError::PolicyError(
            "branch_lineage not implemented by this WorldStore".into(),
        ))
    }

    fn branch_intents(&self, _world: &WorldId, _branch: &BranchId) -> SpiResult<Vec<IntentRecord>> {
        Ok(Vec::new())
    }

    fn branch_replay_log(
        &self,
        _world: &WorldId,
        _branch: &BranchId,
    ) -> SpiResult<BranchReplayLog> {
        Err(SpiError::PolicyError(
            "branch_replay_log not implemented by this WorldStore".into(),
        ))
    }

    fn commit_envelope(
        &self,
        expected_head: &HeadDigest,
        envelope: &WorldCommitEnvelope,
    ) -> SpiResult<CommitReceipt> {
        if envelope.trigger_webhooks {
            return Err(SpiError::PolicyError(
                "world commit envelope forbids webhook emission".into(),
            ));
        }
        self.commit_cas(expected_head, &envelope.delta, &envelope.receipt_meta)
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_canonize(
        &self,
        _expected_target_head: &HeadDigest,
        _target_delta: &WorldDelta,
        _meta: &StepReceiptMeta,
        _source_branch: &BranchId,
        _source_head: &HeadDigest,
        _source_snapshot_iri: Option<&str>,
        _strategy: CanonizeStrategy,
        _appended_intents: &[IntentRecord],
        _anchored_at: Option<&str>,
    ) -> SpiResult<CommitReceipt> {
        Err(SpiError::PolicyError(
            "commit_canonize not implemented by this WorldStore".into(),
        ))
    }

    fn revert_commit(
        &self,
        _world: &WorldId,
        _branch: &BranchId,
        _exec_id: &str,
        _actor: Option<&str>,
        _anchored_at: Option<&str>,
    ) -> SpiResult<RevertReceipt> {
        Err(SpiError::PolicyError(
            "revert_commit not implemented by this WorldStore".into(),
        ))
    }
}

/// 2. Variable-structure hybrid dynamical system SPI (topology-lifted ODE + event root finding).
pub trait DynamicsKernel: Send + Sync {
    fn compile_from_view(
        &self,
        view: &dyn WorldView,
        templates: &[FlowTemplate],
        rules: &[ThresholdRule],
    ) -> SpiResult<CompiledDynamics>;

    fn integrate_until(
        &self,
        system: &CompiledDynamics,
        state: &ContinuousSnapshot,
        horizon: f64,
        budget: &IntegrationBudget,
    ) -> SpiResult<IntegrationSegment>;

    /// Unidirectionally derives `st:*` influence and loop quads for `:schema_inferred` (`DEC-007`).
    fn derive_schema_inferred(
        &self,
        _bundle: &MechanismBundle,
        _prefixes: &PrefixMap,
    ) -> SpiResult<Vec<Quad>> {
        Ok(Vec::new())
    }

    /// Checks partial-derivative sign consistency when upgrading `Qualitative` equations to `Calibrated` (`DEC-007`).
    fn validate_calibrated_upgrade(
        &self,
        _old: &MechanismBundle,
        _new: &MechanismBundle,
        _prefixes: &PrefixMap,
    ) -> SpiResult<Vec<crate::diag::DiagnosticItem>> {
        Ok(Vec::new())
    }
}

/// 3. Four-valued epistemic logic and non-interfering actor projection SPI.
pub trait EpistemicEngine: Send + Sync {
    fn project_view(&self, view: &dyn WorldView, actor: &ActorId) -> SpiResult<ActorView>;
    fn project_reader_view(
        &self,
        _view: &dyn WorldView,
        _log: &BranchReplayLog,
        _reveal_cursor: u64,
        _revealed_events: &std::collections::BTreeSet<String>,
    ) -> SpiResult<ReaderView> {
        Err(SpiError::PolicyError(
            "project_reader_view not implemented by this EpistemicEngine".into(),
        ))
    }
    fn eval_truth4(&self, actor_view: &ActorView, expr: &ConditionExpr) -> SpiResult<Truth4>;
    fn propagate_observation(
        &self,
        view: &dyn WorldView,
        event: &CommittedEvent,
    ) -> SpiResult<Vec<CognitionDelta>>;
}

/// 4. Parameterized dynamic action grounding and Tier-2 patch validation SPI.
pub trait ActionGrounder: Send + Sync {
    fn ground_actions(
        &self,
        actor_view: &ActorView,
        schemas: &[ActionSchema],
    ) -> SpiResult<Vec<GroundedAction>>;

    fn apply_action(
        &self,
        actor_view: &ActorView,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
    ) -> SpiResult<WorldDelta>;

    /// Dual-track action application checking cognitive guards/static-Private preconditions
    /// on `actor_view` while checking physical preconditions & old-value deletes on `world_view`.
    fn apply_action_in_world(
        &self,
        _world_view: &dyn WorldView,
        actor_view: &ActorView,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
    ) -> SpiResult<WorldDelta> {
        self.apply_action(actor_view, invocation, schemas)
    }

    fn validate_patch(
        &self,
        view: &dyn WorldView,
        patch: &MechanismPatch,
    ) -> SpiResult<PatchValidationReport>;
}

/// 5. Left-brain hybrid planning and bifurcation probing SPI (implemented in Phase M2).
pub trait HybridPlanner: Send + Sync {
    fn search_witnesses(
        &self,
        scratch: &mut dyn ScratchWorld,
        goal: &GoalSpec,
        budget: &SearchBudget,
    ) -> SpiResult<PlanSearchResult>;

    fn probe_bifurcations(
        &self,
        scratch: &mut dyn ScratchWorld,
        horizon: f64,
        budget: &SearchBudget,
    ) -> SpiResult<Vec<TippingPoint>>;
}

/// 6. Pluggable System-1/2 decision policy SPI (implemented in Phase M2).
pub trait DecisionPolicy: Send + Sync {
    fn select(
        &self,
        actor_view: &ActorView,
        grounded: &[GroundedAction],
        lookahead: &[ActionConsequencePreview],
    ) -> SpiResult<PolicyDecision>;
}

/// 7. K8s-style admission and audit interception hook chain SPI.
pub trait AdmissionHook: Send + Sync {
    fn before_step(&self, ctx: &StepContext) -> SpiResult<()>;
    fn after_step(&self, ctx: &StepContext, proposed: &WorldDelta) -> SpiResult<()>;
}
