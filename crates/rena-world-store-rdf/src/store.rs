use crate::branch_cow::effective_state_triples;
use crate::branch_meta::{load_cow_meta, CowBranchMeta};
use crate::branch_prov::{read_all_intent_records, read_branch_genesis, read_intent_records};
use crate::branch_schema::{
    branch_has_schema_v2, collect_branch_schema_quads, compute_schema_digest,
    decode_branch_schema_anchor, replace_branch_schema_anchor, SchemaLruCache,
    DEFAULT_SCHEMA_CACHE_CAPACITY,
};
use crate::codec::{parse_turtle_world, term_identity};
use crate::ec_emit::{build_branch_event_calculus, replace_schema_inferred_graph};
use crate::scratch::{RdfScratchWorld, RdfWorldSnapshot};
use crate::shacl_gate::{compute_schema_subclass_closure, replace_schema_turtle_tx};
use crate::shacl_mech::validate_mechanism_bundle_shacl;
use crate::store_tx::{commit_cas_tx, commit_envelope_tx};
use crate::store_tx_canonize::{commit_canonize_tx, revert_commit_tx};
use crate::store_tx_lifecycle::{fork_branch_tx, init_branch_tx};
use rena_owl::ec::EventCalculus;
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, Graph, WriteTx};
use rena_world_spi::{
    branch_ec_graph_iri, branch_schema_inferred_graph_iri, BranchGcReport, BranchGcRequest,
    BranchId, BranchLineageInfo, BranchQuotaPolicy, BranchReplayLog, CanonizeStrategy,
    CommitReceipt, HeadDigest, IntentRecord, MechanismBundle, RevertReceipt, ScratchWorld,
    SpiError, SpiResult, StepReceiptMeta, WorldCommitEnvelope, WorldDelta, WorldId, WorldStore,
    WorldView,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, RwLock};

type WorldDefaultsMap = BTreeMap<WorldId, (Arc<MechanismBundle>, [u8; 32])>;
pub(crate) type BranchStateCache = BTreeMap<(String, String), (HeadDigest, Arc<Vec<Quad>>)>;

/// Native RDF multi-named-graph `WorldStore` backed directly by `rena_storage::Dataset`.
pub struct RdfWorldStore<D: Dataset> {
    pub(crate) dataset: Arc<D>,
    pub(crate) schema_cache: RwLock<SchemaLruCache>,
    pub(crate) state_cache: RwLock<BranchStateCache>,
    pub(crate) world_defaults: RwLock<WorldDefaultsMap>,
    pub(crate) quota_policy: Arc<RwLock<BranchQuotaPolicy>>,
    pub(crate) cas_lock: Mutex<()>,
}

fn cache_err() -> SpiError {
    SpiError::Storage("schema cache lock poisoned".into())
}

impl<D: Dataset> RdfWorldStore<D> {
    pub fn new(dataset: Arc<D>) -> Self {
        Self::with_schema_cache_capacity(dataset, DEFAULT_SCHEMA_CACHE_CAPACITY)
    }

    pub fn with_schema_cache_capacity(dataset: Arc<D>, capacity: usize) -> Self {
        Self::with_shared_quota_policy_and_capacity(
            dataset,
            capacity,
            Arc::new(RwLock::new(BranchQuotaPolicy::default())),
        )
    }

    pub fn with_quota_policy(dataset: Arc<D>, policy: BranchQuotaPolicy) -> SpiResult<Self> {
        policy.validate()?;
        Ok(Self::with_shared_quota_policy(
            dataset,
            Arc::new(RwLock::new(policy)),
        ))
    }

    pub fn with_shared_quota_policy(
        dataset: Arc<D>,
        quota_policy: Arc<RwLock<BranchQuotaPolicy>>,
    ) -> Self {
        Self::with_shared_quota_policy_and_capacity(
            dataset,
            DEFAULT_SCHEMA_CACHE_CAPACITY,
            quota_policy,
        )
    }

    fn with_shared_quota_policy_and_capacity(
        dataset: Arc<D>,
        capacity: usize,
        quota_policy: Arc<RwLock<BranchQuotaPolicy>>,
    ) -> Self {
        Self {
            dataset,
            schema_cache: RwLock::new(SchemaLruCache::new(capacity)),
            state_cache: RwLock::new(BTreeMap::new()),
            world_defaults: RwLock::new(BTreeMap::new()),
            quota_policy,
            cas_lock: Mutex::new(()),
        }
    }

    pub fn quota_policy(&self) -> SpiResult<BranchQuotaPolicy> {
        self.quota_policy
            .read()
            .map(|g| *g)
            .map_err(|_| SpiError::Storage("quota policy lock poisoned".into()))
    }

    pub fn set_quota_policy(&self, policy: BranchQuotaPolicy) -> SpiResult<()> {
        policy.validate()?;
        let mut guard = self
            .quota_policy
            .write()
            .map_err(|_| SpiError::Storage("quota policy lock poisoned".into()))?;
        *guard = policy;
        Ok(())
    }

    pub fn gc_branch_proposals(
        &self,
        world: &str,
        branch: &str,
        req: &BranchGcRequest,
    ) -> SpiResult<BranchGcReport>
    where
        D: Send + Sync + 'static,
        D::G: Send + Sync,
    {
        crate::gc::gc_branch_proposals_tx(self, world, branch, req)
    }

    pub fn dataset(&self) -> &Arc<D> {
        &self.dataset
    }

    pub fn schema_cache_len(&self) -> SpiResult<usize> {
        Ok(self.schema_cache.read().map_err(|_| cache_err())?.len())
    }

    pub fn schema_cache_contains(&self, digest: &[u8; 32]) -> SpiResult<bool> {
        Ok(self
            .schema_cache
            .read()
            .map_err(|_| cache_err())?
            .contains(digest))
    }

    pub(crate) fn put_schema_cache(
        &self,
        digest: [u8; 32],
        arc: Arc<MechanismBundle>,
    ) -> SpiResult<()> {
        self.schema_cache
            .write()
            .map_err(|_| cache_err())?
            .put(digest, arc);
        Ok(())
    }

    pub fn set_mechanisms(
        &self,
        world_id: impl Into<String>,
        bundle: MechanismBundle,
    ) -> SpiResult<()> {
        let (digest, _) = compute_schema_digest(&bundle)?;
        let mut guard = self
            .world_defaults
            .write()
            .map_err(|_| SpiError::Storage("world defaults lock poisoned".into()))?;
        guard.insert(world_id.into(), (Arc::new(bundle), digest));
        Ok(())
    }

    pub fn init_branch_from_turtle(
        &self,
        world_id: impl Into<String>,
        branch_id: impl Into<String>,
        ttl_bytes: &[u8],
        mechanisms: Option<MechanismBundle>,
    ) -> SpiResult<HeadDigest> {
        let world_id = world_id.into();
        let branch_id = branch_id.into();
        let inherit = parse_turtle_world(ttl_bytes)?.state_triples.is_empty();
        self.init_branch_with_meta(
            &world_id,
            &branch_id,
            ttl_bytes,
            mechanisms,
            "https://rena.dev/world/",
            "jg",
            inherit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn init_branch_with_meta(
        &self,
        world_id: &str,
        branch_id: &str,
        ttl_bytes: &[u8],
        mechanisms: Option<MechanismBundle>,
        base_ns: &str,
        prefix: &str,
        inherit_default_graph: bool,
    ) -> SpiResult<HeadDigest> {
        init_branch_tx(
            self,
            world_id,
            branch_id,
            ttl_bytes,
            mechanisms,
            base_ns,
            prefix,
            inherit_default_graph,
        )
    }

    pub(crate) fn graph(&self) -> SpiResult<D::G> {
        self.dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))
    }

    pub(crate) fn load_snapshot_with_meta_on_graph(
        &self,
        g: &D::G,
        world: &str,
        branch: &str,
    ) -> SpiResult<(CowBranchMeta, RdfWorldSnapshot)> {
        let meta = load_cow_meta(g, world, branch)?;
        let triples = effective_state_triples(g, &meta)?;
        let aux = self.load_branch_auxiliary(g, &meta, world, branch)?;
        let mut snap = RdfWorldSnapshot {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            current_time: meta.current_time,
            prefixes: aux.prefixes,
            mechanisms: aux.mechanisms,
            schema_digest: aux.schema_digest,
            triples,
            by_sp: BTreeMap::new(),
            cognition: aux.cognition,
            events: aux.events,
            thresholds: meta.thresholds.clone(),
            subclass_map: aux.subclass_map,
            schema_quads: aux.schema_quads,
            write_gates: aux.write_gates,
            head_digest: HeadDigest::new(),
        };
        snap.rebuild_indexes();
        Ok((meta, snap))
    }

    pub fn load_snapshot_on_graph(
        &self,
        g: &D::G,
        world: &str,
        branch: &str,
    ) -> SpiResult<RdfWorldSnapshot> {
        self.load_snapshot_with_meta_on_graph(g, world, branch)
            .map(|(_, snap)| snap)
    }

    pub(crate) fn load_snapshot(&self, world: &str, branch: &str) -> SpiResult<RdfWorldSnapshot> {
        let g = self.graph()?;
        self.load_snapshot_on_graph(&g, world, branch)
    }

    fn lock_cas(&self) -> SpiResult<std::sync::MutexGuard<'_, ()>> {
        self.cas_lock
            .lock()
            .map_err(|_| SpiError::Storage("cas lock poisoned".into()))
    }

    pub fn set_schema_turtle(&self, world_id: &str, ttl_bytes: &[u8]) -> SpiResult<()> {
        let _guard = self.lock_cas()?;
        replace_schema_turtle_tx(self.dataset.as_ref(), world_id, ttl_bytes)
    }

    pub fn replace_schema_inferred(
        &self,
        world_id: &str,
        branch_id: &str,
        quads: &[Quad],
    ) -> SpiResult<()> {
        let _guard = self.lock_cas()?;
        let g = self.graph()?;
        let mut tx = self
            .dataset
            .begin_write()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        replace_schema_inferred_graph(&g, tx.as_mut(), world_id, branch_id, quads)?;
        drop(g);
        tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
        Ok(())
    }

    fn graph_quads(&self, graph_iri: String) -> SpiResult<Vec<Quad>> {
        let g = self.graph()?;
        Ok(
            g.quads_in_graph(&NamedNode::new(graph_iri), None, None, None)
                .collect(),
        )
    }

    pub fn branch_ec_quads(&self, world_id: &str, branch_id: &str) -> SpiResult<Vec<Quad>> {
        self.graph_quads(branch_ec_graph_iri(world_id, branch_id))
    }

    pub fn branch_schema_inferred_quads(
        &self,
        world_id: &str,
        branch_id: &str,
    ) -> SpiResult<Vec<Quad>> {
        self.graph_quads(branch_schema_inferred_graph_iri(world_id, branch_id))
    }

    pub fn build_event_calculus(
        &self,
        world_id: &str,
        branch_id: &str,
    ) -> SpiResult<EventCalculus> {
        let g = self.graph()?;
        build_branch_event_calculus(&g, world_id, branch_id)
    }
}

impl<D: Dataset + Send + Sync + 'static> WorldStore for RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    fn snapshot(&self, world: &WorldId, branch: &BranchId) -> SpiResult<Box<dyn WorldView>> {
        Ok(Box::new(self.load_snapshot(world, branch)?))
    }

    fn fork_scratch(&self, view: &dyn WorldView) -> SpiResult<Box<dyn ScratchWorld>> {
        let mut triples = BTreeSet::new();
        let mut cognition = BTreeMap::new();
        for q in view.state_quads() {
            triples.insert((q.s.clone(), q.p.clone(), q.o.clone()));
            let sid = term_identity(&q.s);
            if let std::collections::btree_map::Entry::Vacant(e) = cognition.entry(sid.clone()) {
                let c = view.cognition_for(&sid);
                if !c.is_empty() {
                    e.insert(c);
                }
            }
        }
        let mechanisms = view.mechanisms_arc();
        let schema_digest = match view.schema_digest() {
            Some(d) => Some(d),
            None => match mechanisms.as_deref() {
                Some(m) => Some(compute_schema_digest(m)?.0),
                None => None,
            },
        };
        let subclass_map = self
            .graph()
            .ok()
            .map(|g| compute_schema_subclass_closure(&g, view.world_id()).0)
            .unwrap_or_default();
        let write_gates = view
            .write_gates()
            .into_iter()
            .map(|wg| {
                (
                    (wg.subject.clone(), wg.predicate.clone(), wg.object.clone()),
                    wg,
                )
            })
            .collect();
        let mut snap = RdfWorldSnapshot {
            world_id: view.world_id().clone(),
            branch_id: view.branch_id().clone(),
            current_time: view.current_time(),
            prefixes: view.prefixes().clone(),
            mechanisms,
            schema_digest,
            triples,
            by_sp: BTreeMap::new(),
            cognition,
            events: view.events(),
            thresholds: view.threshold_states(),
            subclass_map,
            schema_quads: view.schema_quads(),
            write_gates,
            head_digest: view.head_digest().clone(),
        };
        snap.rebuild_indexes();
        Ok(Box::new(RdfScratchWorld::from_snapshot(snap)))
    }

    fn fork_branch(
        &self,
        world: &WorldId,
        from_branch: &BranchId,
        new_branch: &BranchId,
    ) -> SpiResult<HeadDigest> {
        fork_branch_tx(self, world, from_branch, new_branch)
    }

    fn commit_cas(
        &self,
        expected_head: &HeadDigest,
        delta: &WorldDelta,
        receipt_meta: &StepReceiptMeta,
    ) -> SpiResult<CommitReceipt> {
        commit_cas_tx(self, expected_head, delta, receipt_meta)
    }

    fn branch_lineage(&self, world: &WorldId, branch: &BranchId) -> SpiResult<BranchLineageInfo> {
        let g = self.graph()?;
        let meta = load_cow_meta(&g, world, branch)?;
        Ok(BranchLineageInfo {
            world_id: meta.world_id,
            branch_id: meta.branch_id,
            parent_branch: meta.parent_branch,
            fork_base_head: meta.fork_base_head,
            fork_base_snapshot_iri: meta.fork_base_snapshot_iri,
            current_head: meta.head_digest,
            head_snapshot_iri: meta.head_snapshot_iri,
        })
    }

    fn branch_intents(&self, world: &WorldId, branch: &BranchId) -> SpiResult<Vec<IntentRecord>> {
        let g = self.graph()?;
        let _ = load_cow_meta(&g, world, branch)?;
        read_intent_records(&g, world, branch)
    }

    fn branch_replay_log(&self, world: &WorldId, branch: &BranchId) -> SpiResult<BranchReplayLog> {
        let g = self.graph()?;
        let _ = load_cow_meta(&g, world, branch)?;
        Ok(BranchReplayLog {
            genesis: read_branch_genesis(&g, world, branch)?,
            entries: read_all_intent_records(&g, world, branch)?,
        })
    }

    fn commit_envelope(
        &self,
        expected_head: &HeadDigest,
        envelope: &WorldCommitEnvelope,
    ) -> SpiResult<CommitReceipt> {
        commit_envelope_tx(self, expected_head, envelope)
    }

    fn commit_canonize(
        &self,
        expected_target_head: &HeadDigest,
        target_delta: &WorldDelta,
        meta: &StepReceiptMeta,
        source_branch: &BranchId,
        source_head: &HeadDigest,
        source_snapshot_iri: Option<&str>,
        strategy: CanonizeStrategy,
        appended_intents: &[IntentRecord],
        anchored_at: Option<&str>,
    ) -> SpiResult<CommitReceipt> {
        commit_canonize_tx(
            self,
            expected_target_head,
            target_delta,
            meta,
            source_branch,
            source_head,
            source_snapshot_iri,
            strategy,
            appended_intents,
            anchored_at,
        )
    }

    fn revert_commit(
        &self,
        world: &WorldId,
        branch: &BranchId,
        exec_id: &str,
        actor: Option<&str>,
        anchored_at: Option<&str>,
    ) -> SpiResult<RevertReceipt> {
        revert_commit_tx(self, world, branch, exec_id, actor, anchored_at)
    }
}

impl<D: Dataset> RdfWorldStore<D> {
    /// Upgrades a legacy single-anchor (`v1`) branch `:schema` graph to dual-projected `:schema v2` (`mech:*`)
    /// after validating via `rena-shacl` before `begin_write`, with 0 `head_digest` drift.
    pub fn migrate_branch_schema_v1_to_v2(
        &self,
        world_id: &str,
        branch_id: &str,
    ) -> SpiResult<bool> {
        let _guard = self.lock_cas()?;
        let g = self.graph()?;
        let meta = load_cow_meta(&g, world_id, branch_id)?;
        if branch_has_schema_v2(&g, world_id, branch_id) {
            return Ok(false);
        }
        let Some((bundle, digest)) =
            decode_branch_schema_anchor(&g, world_id, branch_id, meta.schema_digest)?
        else {
            return Ok(false);
        };
        validate_mechanism_bundle_shacl(&g, world_id, branch_id, &bundle)?;
        let existing_quads = collect_branch_schema_quads(&g, world_id, branch_id);
        drop(g);

        let mut tx = self
            .dataset
            .begin_write()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        replace_branch_schema_anchor(&existing_quads, tx.as_mut(), world_id, branch_id, &bundle)?;
        tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
        self.put_schema_cache(digest, Arc::new(bundle))?;
        Ok(true)
    }
}
