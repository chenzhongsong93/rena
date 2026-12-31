use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_plugin_spi::{PluginManifest, PluginRegistry, PluginResult, RenaPlugin};
use rena_rdf::term::Term;
use rena_storage::{Dataset, DiskDataset, MemoryDataset};
use rena_world_compiler::ProgressiveWorldCompiler;
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_kernel::{AdvanceSummary, FiniteValueAdmissionHook, PatchProbeConfig, WorldKernel};
use rena_world_planner::{BeamHybridPlanner, MultiActorTurnSpec, TurnSearchOutcome, TurnWitness};
use rena_world_policy::{PointwiseCalibratedPolicy, RuleBaselinePolicy, UtilityLookaheadPolicy};
use rena_world_spi::{
    ActionConsequencePreview, ActionGrounder, ActionInvocation, ActionSchema, ActorId, ActorView,
    AdmissionHook, BranchId, BranchMetadata, BranchQuotaPolicy, CommitReceipt, DecisionPolicy,
    DynamicsKernel, EpistemicEngine, GoalSpec, GroundedAction, HeadDigest, HybridPlanner,
    IntegrationBudget, MechanismBundle, MechanismPatch, PatchValidationReport, PlanSearchResult,
    PolicyDecision, SearchBudget, SpiError, SpiResult, StepReceiptMeta, TippingPoint, WorldDelta,
    WorldId, WorldStore, WorldView,
};
use rena_world_store_mem::MemoryWorldStore;
use rena_world_store_rdf::{DynRdfWorldStore, RdfWorldStore};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) enum StoreBackend {
    Mem(Arc<MemoryWorldStore>),
    Rdf(Arc<dyn DynRdfWorldStore>),
}

impl StoreBackend {
    pub(crate) fn as_world_store(&self) -> Arc<dyn WorldStore> {
        match self {
            Self::Mem(s) => s.clone(),
            Self::Rdf(s) => s.clone(),
        }
    }

    pub(crate) fn as_plugin(&self) -> Arc<dyn RenaPlugin> {
        match self {
            Self::Mem(s) => s.clone(),
            Self::Rdf(s) => s.clone(),
        }
    }
}

/// L6 Composition Root wiring SPI kernel, dynamics, epistemic engine, stores, planner, and policies.
pub struct WorldEngine {
    pub(crate) backend: StoreBackend,
    pub(crate) dynamics: Arc<dyn DynamicsKernel>,
    pub(crate) epistemic: Arc<dyn EpistemicEngine>,
    pub(crate) grounder: Arc<dyn ActionGrounder>,
    pub(crate) kernel: WorldKernel,
    planner: Arc<BeamHybridPlanner>,
    pub(crate) focus_shadow: Arc<crate::shadow_focus::FocusPolicyTracker>,
    pub(crate) focus_budget: Arc<crate::focus_budget::FocusBudgetHook>,
}

impl WorldEngine {
    fn from_backend(backend: StoreBackend) -> Self {
        let store = backend.as_world_store();
        let dynamics: Arc<dyn DynamicsKernel> = Arc::new(Rk4HybridDynamicsKernel);
        let epistemic: Arc<dyn EpistemicEngine> = Arc::new(DefaultEpistemicEngine);
        let grounder: Arc<dyn ActionGrounder> = Arc::new(DefaultActionGrounder);
        let focus_budget = Arc::new(crate::focus_budget::FocusBudgetHook::new(
            store.clone(),
            crate::focus_budget::FocusBudgetMode::Shadow,
        ));
        let kernel = WorldKernel::new(store, dynamics.clone(), epistemic.clone(), grounder.clone())
            .with_hook(Arc::new(FiniteValueAdmissionHook))
            .with_hook(focus_budget.clone());
        let planner = Arc::new(BeamHybridPlanner::new(
            dynamics.clone(),
            epistemic.clone(),
            grounder.clone(),
        ));
        Self {
            backend,
            dynamics,
            epistemic,
            grounder,
            kernel,
            planner,
            focus_shadow: Arc::new(Default::default()),
            focus_budget,
        }
    }

    /// Registers this engine's active storage and all default L5b capability plugins.
    pub fn register_capability_plugins(&self, registry: &mut PluginRegistry) -> PluginResult<()> {
        let plugins: Vec<Arc<dyn RenaPlugin>> = vec![
            self.backend.as_plugin(),
            Arc::new(Rk4HybridDynamicsKernel),
            Arc::new(DefaultEpistemicEngine),
            Arc::new(DefaultActionGrounder),
            self.planner.clone(),
            Arc::new(UtilityLookaheadPolicy::default()),
            Arc::new(RuleBaselinePolicy::default()),
            Arc::new(PointwiseCalibratedPolicy::default()),
            Arc::new(ProgressiveWorldCompiler),
        ];
        for plugin in plugins {
            registry.register_plugin(plugin)?;
        }
        Ok(())
    }

    /// Returns manifests for all L5b capability plugins currently wired into this `WorldEngine`.
    pub fn plugin_manifests(&self) -> Vec<PluginManifest> {
        let mut registry = PluginRegistry::new();
        if self.register_capability_plugins(&mut registry).is_ok() {
            registry
                .list_plugins()
                .into_iter()
                .map(|entry| entry.manifest)
                .collect()
        } else {
            Vec::new()
        }
    }

    pub fn open_memory() -> Self {
        Self::from_backend(StoreBackend::Mem(Arc::new(MemoryWorldStore::new())))
    }

    pub fn open_rdf_memory() -> Self {
        let dataset = Arc::new(MemoryDataset::new(0));
        Self::from_dataset(dataset)
    }

    pub fn open_rdf_disk(path: impl AsRef<Path>) -> SpiResult<Self> {
        let dataset = DiskDataset::open(path.as_ref(), 16)
            .map_err(|e| SpiError::Storage(format!("DiskDataset::open failed: {e}")))?;
        Ok(Self::from_dataset(Arc::new(dataset)))
    }

    pub fn from_dataset<D: Dataset + Send + Sync + 'static>(dataset: Arc<D>) -> Self
    where
        D::G: Send + Sync,
    {
        Self::from_backend(StoreBackend::Rdf(Arc::new(RdfWorldStore::new(dataset))))
    }

    pub fn from_dataset_with_quota<D: Dataset + Send + Sync + 'static>(
        dataset: Arc<D>,
        quota_policy: Arc<std::sync::RwLock<BranchQuotaPolicy>>,
    ) -> Self
    where
        D::G: Send + Sync,
    {
        Self::from_backend(StoreBackend::Rdf(Arc::new(
            RdfWorldStore::with_shared_quota_policy(dataset, quota_policy),
        )))
    }

    pub fn with_hook(mut self, hook: Arc<dyn AdmissionHook>) -> Self {
        self.kernel = self.kernel.with_hook(hook);
        self
    }

    pub fn init_branch_from_turtle(
        &self,
        world: &str,
        branch: &str,
        turtle: &[u8],
        mechanisms: Option<MechanismBundle>,
    ) -> SpiResult<HeadDigest> {
        let head = match &self.backend {
            StoreBackend::Mem(s) => s.init_branch_from_turtle(world, branch, turtle, mechanisms),
            StoreBackend::Rdf(s) => s.init_branch_from_turtle(world, branch, turtle, mechanisms),
        }?;
        self.try_sync_branch_schema_inferred(world, branch);
        Ok(head)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn init_branch_with_meta(
        &self,
        world: &str,
        branch: &str,
        turtle: &[u8],
        mechanisms: Option<MechanismBundle>,
        base_ns: &str,
        prefix: &str,
        inherit_default_graph: bool,
    ) -> SpiResult<HeadDigest> {
        let head = match &self.backend {
            StoreBackend::Mem(s) => s.init_branch_from_turtle(world, branch, turtle, mechanisms),
            StoreBackend::Rdf(s) => s.init_branch_with_meta(
                world,
                branch,
                turtle,
                mechanisms,
                base_ns,
                prefix,
                inherit_default_graph,
            ),
        }?;
        self.try_sync_branch_schema_inferred(world, branch);
        Ok(head)
    }

    pub fn set_mechanisms(&self, world: &str, bundle: MechanismBundle) -> SpiResult<()> {
        match &self.backend {
            StoreBackend::Mem(s) => s.set_mechanisms(world, bundle),
            StoreBackend::Rdf(s) => s.set_mechanisms(world, bundle),
        }
    }

    pub fn commit_delta(
        &self,
        expected_head: &HeadDigest,
        delta: &WorldDelta,
        meta: &StepReceiptMeta,
    ) -> SpiResult<CommitReceipt> {
        self.commit_delta_guarded(expected_head, delta, meta)
    }

    pub fn overwrite_double_property(
        &self,
        world: &str,
        branch: &str,
        subject: &str,
        predicate: &str,
        value: f64,
    ) -> SpiResult<HeadDigest> {
        match &self.backend {
            StoreBackend::Mem(s) => {
                s.overwrite_double_property(world, branch, subject, predicate, value)
            }
            StoreBackend::Rdf(s) => {
                s.overwrite_double_property(world, branch, subject, predicate, value)
            }
        }
    }

    pub fn snapshot(&self, world: &WorldId, branch: &BranchId) -> SpiResult<Box<dyn WorldView>> {
        self.kernel.snapshot(world, branch)
    }

    pub fn project_actor_view(
        &self,
        world: &WorldId,
        branch: &BranchId,
        actor: &ActorId,
    ) -> SpiResult<ActorView> {
        self.kernel.project_actor_view(world, branch, actor)
    }

    pub fn ground_actions_for(
        &self,
        world: &WorldId,
        branch: &BranchId,
        actor: &ActorId,
        schemas: &[ActionSchema],
    ) -> SpiResult<Vec<GroundedAction>> {
        self.kernel
            .ground_actions_for(world, branch, actor, schemas)
    }

    pub fn query_sparql(&self, sparql: &str) -> SpiResult<Vec<BTreeMap<String, Term>>> {
        match &self.backend {
            StoreBackend::Mem(_) => Err(SpiError::Storage(
                "native SPARQL query requires RDF Dataset backend".into(),
            )),
            StoreBackend::Rdf(s) => s.query_select(sparql),
        }
    }

    pub fn query_sparql_in_branch(
        &self,
        world: &str,
        branch: &str,
        sparql: &str,
    ) -> SpiResult<Vec<BTreeMap<String, Term>>> {
        match &self.backend {
            StoreBackend::Mem(_) => Err(SpiError::Storage(
                "native SPARQL query requires RDF Dataset backend".into(),
            )),
            StoreBackend::Rdf(s) => s.query_select_in_branch(world, branch, sparql),
        }
    }

    pub fn list_branches(&self, world: &str) -> SpiResult<Vec<BranchMetadata>> {
        match &self.backend {
            StoreBackend::Mem(_) => Ok(Vec::new()),
            StoreBackend::Rdf(s) => s.list_branches(world),
        }
    }

    pub fn branch_metadata(&self, world: &str, branch: &str) -> SpiResult<BranchMetadata> {
        match &self.backend {
            StoreBackend::Mem(_) => Err(SpiError::Storage(
                "branch metadata query requires RDF Dataset backend".into(),
            )),
            StoreBackend::Rdf(s) => s.branch_metadata(world, branch),
        }
    }

    pub fn delete_branch(&self, world: &str, branch: &str) -> SpiResult<()> {
        match &self.backend {
            StoreBackend::Mem(_) => Err(SpiError::Storage(
                "branch deletion requires RDF Dataset backend".into(),
            )),
            StoreBackend::Rdf(s) => s.delete_branch(world, branch),
        }
    }

    pub fn step_action(
        &self,
        world: &WorldId,
        branch: &BranchId,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
        operation_id: impl Into<String>,
    ) -> SpiResult<CommitReceipt> {
        self.kernel
            .apply_action_step(world, branch, invocation, schemas, operation_id)
    }

    pub fn step_action_with_cursor(
        &self,
        world: &WorldId,
        branch: &BranchId,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
        operation_id: impl Into<String>,
        reveal_cursor: Option<u64>,
    ) -> SpiResult<CommitReceipt> {
        self.kernel.apply_action_step_with_cursor(
            world,
            branch,
            invocation,
            schemas,
            operation_id,
            reveal_cursor,
        )
    }

    pub fn advance_time(
        &self,
        world: &WorldId,
        branch: &BranchId,
        horizon: f64,
        budget: &IntegrationBudget,
        operation_id: impl Into<String>,
    ) -> SpiResult<AdvanceSummary> {
        let bundle = self
            .kernel
            .snapshot(world, branch)?
            .mechanisms()
            .cloned()
            .ok_or_else(|| SpiError::NotFound("world branch missing MechanismBundle".into()))?;
        self.advance_time_with_bundle(world, branch, horizon, &bundle, budget, operation_id)
    }

    pub fn advance_time_with_bundle(
        &self,
        world: &WorldId,
        branch: &BranchId,
        horizon: f64,
        bundle: &MechanismBundle,
        budget: &IntegrationBudget,
        operation_id: impl Into<String>,
    ) -> SpiResult<AdvanceSummary> {
        let op_id = operation_id.into();
        self.kernel.advance_continuous(
            world,
            branch,
            horizon,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            budget,
            &op_id,
        )
    }

    pub fn fork_branch(
        &self,
        world: &WorldId,
        from_branch: &BranchId,
        new_branch: &BranchId,
    ) -> SpiResult<BranchId> {
        self.kernel.fork_branch(world, from_branch, new_branch)
    }

    pub fn search_witnesses(
        &self,
        world: &WorldId,
        branch: &BranchId,
        goal: &GoalSpec,
        budget: &SearchBudget,
    ) -> SpiResult<PlanSearchResult> {
        let store = self.backend.as_world_store();
        let view = store.snapshot(world, branch)?;
        let mut scratch = store.fork_scratch(view.as_ref())?;
        self.planner
            .search_witnesses(scratch.as_mut(), goal, budget)
    }

    /// 视角受限见证搜索：仅在 `actor` 的主观投影 `MemScratchWorld` 上搜索目标见证，杜绝借 `rehearse(goal)` 探测隐藏事实。
    pub fn search_witnesses_for_actor(
        &self,
        world: &WorldId,
        branch: &BranchId,
        actor: &ActorId,
        goal: &GoalSpec,
        budget: &SearchBudget,
    ) -> SpiResult<PlanSearchResult> {
        let store = self.backend.as_world_store();
        let view = store.snapshot(world, branch)?;
        let actor_view = self.epistemic.project_view(view.as_ref(), actor)?;
        let mut scratch = crate::preview::build_subjective_scratch(
            &actor_view,
            view.as_ref(),
            view.mechanisms(),
        )?;
        self.planner.search_witnesses(&mut scratch, goal, budget)
    }

    pub fn probe_bifurcations(
        &self,
        world: &WorldId,
        branch: &BranchId,
        horizon: f64,
        budget: &SearchBudget,
    ) -> SpiResult<Vec<TippingPoint>> {
        let store = self.backend.as_world_store();
        let view = store.snapshot(world, branch)?;
        let mut scratch = store.fork_scratch(view.as_ref())?;
        self.planner
            .probe_bifurcations(scratch.as_mut(), horizon, budget)
    }

    pub fn search_multi_actor_turns(
        &self,
        world: &WorldId,
        branch: &BranchId,
        spec: &MultiActorTurnSpec,
        budget: &SearchBudget,
    ) -> SpiResult<TurnSearchOutcome> {
        let store = self.backend.as_world_store();
        let view = store.snapshot(world, branch)?;
        let scratch = store.fork_scratch(view.as_ref())?;
        self.planner
            .search_multi_actor_turns(scratch.as_ref(), spec, budget)
    }

    pub fn verify_turn_witness(
        &self,
        world: &WorldId,
        branch: &BranchId,
        spec: &MultiActorTurnSpec,
        witness: &TurnWitness,
    ) -> SpiResult<BTreeMap<String, f64>> {
        let store = self.backend.as_world_store();
        let view = store.snapshot(world, branch)?;
        let scratch = store.fork_scratch(view.as_ref())?;
        self.planner
            .verify_turn_witness(scratch.as_ref(), spec, witness)
    }

    pub fn preview_actions_for(
        &self,
        world: &WorldId,
        branch: &BranchId,
        actor: &ActorId,
        grounded: &[GroundedAction],
        preview_horizon: f64,
        budget: &IntegrationBudget,
    ) -> SpiResult<Vec<ActionConsequencePreview>> {
        crate::preview::preview_actions_for_epistemic(
            self,
            world,
            branch,
            actor,
            grounded,
            preview_horizon,
            budget,
        )
    }

    pub fn select_policy(
        &self,
        policy: &dyn DecisionPolicy,
        actor_view: &ActorView,
        grounded: &[GroundedAction],
        lookahead: &[ActionConsequencePreview],
    ) -> SpiResult<PolicyDecision> {
        policy.select(actor_view, grounded, lookahead)
    }

    pub fn validate_patch(
        &self,
        world: &WorldId,
        branch: &BranchId,
        patch: &MechanismPatch,
        config: &PatchProbeConfig,
    ) -> SpiResult<PatchValidationReport> {
        self.kernel
            .validate_mechanism_patch(world, branch, patch, config)
    }

    pub fn validate_patch_with_delta(
        &self,
        world: &WorldId,
        branch: &BranchId,
        pre_delta: Option<&WorldDelta>,
        patch: &MechanismPatch,
        config: &PatchProbeConfig,
    ) -> SpiResult<PatchValidationReport> {
        self.kernel
            .validate_mechanism_patch_with_delta(world, branch, pre_delta, patch, config)
    }

    pub fn promote_patch(
        &self,
        world: &WorldId,
        branch: &BranchId,
        patch: &MechanismPatch,
        config: &PatchProbeConfig,
        operation_id: impl Into<String>,
        actor: Option<String>,
    ) -> SpiResult<(PatchValidationReport, CommitReceipt)> {
        self.kernel
            .promote_mechanism_patch(world, branch, patch, config, operation_id, actor)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn promote_evolution_step(
        &self,
        world: &WorldId,
        branch: &BranchId,
        expected_head: &HeadDigest,
        base_delta: WorldDelta,
        patch: Option<&MechanismPatch>,
        config: &PatchProbeConfig,
        operation_id: impl Into<String>,
        actor: Option<String>,
    ) -> SpiResult<(Option<PatchValidationReport>, CommitReceipt)> {
        self.kernel.promote_evolution_step(
            world,
            branch,
            expected_head,
            base_delta,
            patch,
            config,
            operation_id,
            actor,
        )
    }
}
