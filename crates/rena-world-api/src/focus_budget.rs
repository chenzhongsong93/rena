//! Living Ontology `FocusBudgetHook` (`Shadow`/`Enforce`), human exemption, and lazy `SpotlightLease` registry (`DEC-013`).

use crate::facade::WorldEngine;
use rena_dynamics_ode::slicer::analyze_backward_slice;
use rena_plugin_spi::PluginCaller;
use rena_world_spi::{
    AdmissionHook, CommitReceipt, HeadDigest, IntentKind, IntentQuad, IntentRecord, SpiError,
    SpiResult, StepContext, StepReceiptMeta, WorldCommitEnvelope, WorldDelta, WorldStore,
    SYS_URN_PREFIX,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

/// Enforcement mode for [`FocusBudgetHook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusBudgetMode {
    #[default]
    Shadow,
    Enforce,
}

/// Quantitative bounds guarded by [`FocusBudgetHook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusBudgetLimits {
    pub max_branch_triples: usize,
    pub max_orphan_writes: usize,
}

impl Default for FocusBudgetLimits {
    fn default() -> Self {
        Self {
            max_branch_triples: 100_000,
            max_orphan_writes: 0,
        }
    }
}

/// Time-bounded lazy focus promotion permitting targeted stock writes without destroying canonical triples.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotlightLease {
    pub branch_id: String,
    pub stock_keys: BTreeSet<String>,
    pub holder: String,
    pub granted_at_step: u64,
    pub expires_at_step: u64,
}

/// Deterministic in-memory registry of branch logical epochs and [`SpotlightLease`] grants.
#[derive(Debug, Default)]
pub struct SpotlightLeaseRegistry {
    epochs: RwLock<BTreeMap<String, u64>>,
    leases: RwLock<BTreeMap<String, Vec<SpotlightLease>>>,
}

impl SpotlightLeaseRegistry {
    pub fn current_epoch(&self, branch_id: &str) -> u64 {
        self.epochs
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(branch_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn grant_lease(
        &self,
        branch_id: &str,
        stock_keys: BTreeSet<String>,
        holder: &str,
        ttl_steps: u64,
    ) -> SpotlightLease {
        let now = self.current_epoch(branch_id);
        let lease = SpotlightLease {
            branch_id: branch_id.to_string(),
            stock_keys,
            holder: holder.to_string(),
            granted_at_step: now,
            expires_at_step: now.saturating_add(ttl_steps),
        };
        let mut guard = self.leases.write().unwrap_or_else(|p| p.into_inner());
        let list = guard.entry(branch_id.to_string()).or_default();
        list.retain(|l| l.expires_at_step > now);
        list.push(lease.clone());
        lease
    }

    pub fn advance_epoch(&self, branch_id: &str) -> u64 {
        let next = {
            let mut ep = self.epochs.write().unwrap_or_else(|p| p.into_inner());
            let slot = ep.entry(branch_id.to_string()).or_insert(0);
            *slot = slot.saturating_add(1);
            *slot
        };
        let _ = self.prune_expired(branch_id);
        next
    }

    pub fn prune_expired(&self, branch_id: &str) -> Vec<SpotlightLease> {
        let now = self.current_epoch(branch_id);
        let mut guard = self.leases.write().unwrap_or_else(|p| p.into_inner());
        let Some(list) = guard.get_mut(branch_id) else {
            return Vec::new();
        };
        let mut expired = Vec::new();
        let mut active = Vec::new();
        for item in list.drain(..) {
            if item.expires_at_step <= now {
                expired.push(item);
            } else {
                active.push(item);
            }
        }
        *list = active;
        expired
    }

    pub fn active_leased_stocks(&self, branch_id: &str) -> BTreeSet<String> {
        let now = self.current_epoch(branch_id);
        let guard = self.leases.read().unwrap_or_else(|p| p.into_inner());
        let Some(list) = guard.get(branch_id) else {
            return BTreeSet::new();
        };
        let mut out = BTreeSet::new();
        for lease in list {
            if lease.expires_at_step > now {
                out.extend(lease.stock_keys.iter().cloned());
            }
        }
        out
    }
}

/// Admission guard enforcing focus budgets, `DormantSeed` & `SpotlightLease` exemptions, and human principal exemptions.
pub struct FocusBudgetHook {
    store: Arc<dyn WorldStore>,
    mode: RwLock<FocusBudgetMode>,
    limits: RwLock<FocusBudgetLimits>,
    leases: Arc<SpotlightLeaseRegistry>,
}

impl FocusBudgetHook {
    pub fn new(store: Arc<dyn WorldStore>, mode: FocusBudgetMode) -> Self {
        Self {
            store,
            mode: RwLock::new(mode),
            limits: RwLock::new(FocusBudgetLimits::default()),
            leases: Arc::new(SpotlightLeaseRegistry::default()),
        }
    }

    pub fn mode(&self) -> FocusBudgetMode {
        *self.mode.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_mode(&self, mode: FocusBudgetMode) {
        *self.mode.write().unwrap_or_else(|p| p.into_inner()) = mode;
    }

    pub fn limits(&self) -> FocusBudgetLimits {
        *self.limits.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_limits(&self, limits: FocusBudgetLimits) {
        *self.limits.write().unwrap_or_else(|p| p.into_inner()) = limits;
    }

    pub fn leases(&self) -> &Arc<SpotlightLeaseRegistry> {
        &self.leases
    }
}

fn pred_local_name(iri: &str) -> String {
    let tail = iri
        .rsplit_once('#')
        .or_else(|| iri.rsplit_once('/'))
        .map(|(_, s)| s)
        .unwrap_or(iri);
    tail.rsplit_once(':')
        .map(|(_, s)| s)
        .unwrap_or(tail)
        .to_string()
}

impl AdmissionHook for FocusBudgetHook {
    fn before_step(&self, _ctx: &StepContext) -> SpiResult<()> {
        Ok(())
    }

    fn after_step(&self, ctx: &StepContext, proposed: &WorldDelta) -> SpiResult<()> {
        if proposed.quad_inserts.is_empty() && proposed.updated_mechanisms.is_none() {
            return Ok(());
        }
        let view = match self.store.snapshot(&ctx.world_id, &ctx.branch_id) {
            Ok(v) => v,
            Err(SpiError::NotFound(_)) => return Ok(()),
            Err(err) => return Err(err),
        };
        let mode = self.mode();
        let limits = self.limits();
        let exempt = ctx
            .caller
            .as_ref()
            .is_some_and(PluginCaller::is_human_exempt);

        let projected_triples = view
            .state_quads()
            .len()
            .saturating_add(proposed.quad_inserts.len());
        if projected_triples > limits.max_branch_triples
            && mode == FocusBudgetMode::Enforce
            && !exempt
        {
            return Err(SpiError::FocusBudgetExceeded(format!(
                "branch '{}' projected triples ({projected_triples}) exceeds max_branch_triples ({})",
                ctx.branch_id, limits.max_branch_triples
            )));
        }

        let effective_bundle = proposed
            .updated_mechanisms
            .as_ref()
            .or_else(|| view.mechanisms());
        let Some(bundle) = effective_bundle else {
            return Ok(());
        };
        let touched_stocks: BTreeSet<String> = proposed
            .quad_inserts
            .iter()
            .filter(|q| !matches!(&q.s, rena_rdf::term::Term::NamedNode(n) if n.0.starts_with(SYS_URN_PREFIX)))
            .map(|q| pred_local_name(&q.p.0))
            .collect();
        if touched_stocks.is_empty() {
            return Ok(());
        }

        let leased_roots: Vec<String> = self
            .leases
            .active_leased_stocks(&ctx.branch_id)
            .into_iter()
            .collect();
        let report = analyze_backward_slice(bundle, Some(view.as_ref()), &leased_roots)?;
        let orphan_set: BTreeSet<String> = report
            .orphan_stocks
            .iter()
            .map(|f| f.stock_key.clone())
            .collect();
        let offending: Vec<String> = touched_stocks
            .iter()
            .filter(|s| orphan_set.contains(*s))
            .cloned()
            .collect();

        if offending.len() > limits.max_orphan_writes && mode == FocusBudgetMode::Enforce && !exempt
        {
            return Err(SpiError::FocusBudgetExceeded(format!(
                "branch '{}' rejected unanchored/orphan stock write ({:?}); use HumanAuthor/TrustedPlatformProxy+on_behalf_of or acquire a SpotlightLease",
                ctx.branch_id, offending
            )));
        }
        Ok(())
    }
}

impl WorldEngine {
    pub fn focus_budget_mode(&self) -> FocusBudgetMode {
        self.focus_budget.mode()
    }

    pub fn set_focus_budget_mode(&self, mode: FocusBudgetMode) {
        self.focus_budget.set_mode(mode);
    }

    pub fn with_focus_budget_mode(self, mode: FocusBudgetMode) -> Self {
        self.focus_budget.set_mode(mode);
        self
    }

    pub fn set_focus_budget_limits(&self, limits: FocusBudgetLimits) {
        self.focus_budget.set_limits(limits);
    }

    pub fn spotlight_leases(&self) -> &Arc<SpotlightLeaseRegistry> {
        self.focus_budget.leases()
    }

    pub fn grant_spotlight_lease(
        &self,
        branch_id: &str,
        stock_keys: BTreeSet<String>,
        holder: &str,
        ttl_steps: u64,
    ) -> SpotlightLease {
        self.focus_budget
            .leases()
            .grant_lease(branch_id, stock_keys, holder, ttl_steps)
    }

    pub fn advance_spotlight_epoch(&self, branch_id: &str) -> u64 {
        self.focus_budget.leases().advance_epoch(branch_id)
    }

    pub(crate) fn commit_delta_guarded(
        &self,
        expected_head: &HeadDigest,
        delta: &WorldDelta,
        meta: &StepReceiptMeta,
    ) -> SpiResult<CommitReceipt> {
        let mut intent = IntentRecord::new(
            0,
            &meta.operation_id,
            meta.actor.clone(),
            &meta.cause,
            IntentKind::Mutate {
                deletes: delta
                    .quad_deletes
                    .iter()
                    .map(IntentQuad::from_quad)
                    .collect(),
                inserts: delta
                    .quad_inserts
                    .iter()
                    .map(IntentQuad::from_quad)
                    .collect(),
                cognition_adds: delta.cognition_adds.clone(),
            },
        );
        intent.reveal_cursor = delta.reveal_cursor;
        let envelope =
            WorldCommitEnvelope::from_delta(delta.clone(), meta.clone()).with_intent(intent);
        self.kernel
            .commit_envelope_guarded(expected_head, &envelope, &meta.operation_id)
    }

    pub(crate) fn run_stage_admission_hooks(
        &self,
        world: &str,
        branch: &str,
        expected_head: &str,
        operation_id: &str,
        actor: Option<&str>,
        delta: &WorldDelta,
    ) -> SpiResult<()> {
        let ctx = StepContext {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            expected_head: expected_head.to_string(),
            actor: actor.map(str::to_string),
            operation_id: operation_id.to_string(),
            caller: rena_world_kernel::hooks::current_active_caller(),
        };
        self.kernel.run_admission_hooks(&ctx, delta)
    }

    pub(crate) fn run_partial_stage_hooks(
        &self,
        world: &str,
        branch: &str,
        expected_head: &str,
        operation_id: &str,
        quads: &[rena_rdf::term::Quad],
        cognition_adds: &[rena_world_spi::CognitionAssertion],
    ) -> SpiResult<()> {
        let finite_for_state: Vec<rena_rdf::term::Quad> = quads
            .iter()
            .filter(|q| match &q.o {
                rena_rdf::term::Term::Literal(lit)
                    if lit
                        .datatype
                        .as_ref()
                        .is_some_and(|d| d.0 == rena_world_spi::XSD_DOUBLE) =>
                {
                    lit.lexical.parse::<f64>().is_ok_and(f64::is_finite)
                }
                _ => true,
            })
            .cloned()
            .collect();
        let delta = WorldDelta {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            quad_inserts: finite_for_state,
            cognition_adds: cognition_adds.to_vec(),
            ..Default::default()
        };
        self.run_stage_admission_hooks(world, branch, expected_head, operation_id, None, &delta)
    }
}
