//! Fast O(1)-fork CoW in-memory `WorldStore` plugin (L5b) for speculative lookahead.

pub mod loader;
pub mod snapshot;

pub use loader::{
    extract_turtle_prefixes, parse_turtle_world, term_from_str_preserving_iri, term_identity,
};
pub use snapshot::{double_literal, MemBranchData, MemScratchWorld, MemWorldView};

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{
    build_recorded_intents, BranchGenesis, BranchId, BranchLineageInfo, BranchReplayLog,
    CanonizeStrategy, CommitReceipt, HeadDigest, IntentRecord, MechanismBundle, PluginKind,
    PluginManifest, RenaPlugin, RevertReceipt, ScratchWorld, SpiError, SpiResult, StepReceiptMeta,
    WorldCommitEnvelope, WorldDelta, WorldId, WorldStore, WorldView, PLUGIN_CONTRACT_V1,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

#[derive(Debug, Clone)]
struct MemUndoEntry {
    post_head: HeadDigest,
    pre_data: MemBranchData,
    pre_intents: Vec<IntentRecord>,
}

/// Thread-safe in-memory CoW store implementing SPI `WorldStore`.
#[derive(Debug, Default)]
pub struct MemoryWorldStore {
    branches: RwLock<BTreeMap<(WorldId, BranchId), MemBranchData>>,
    genesis: RwLock<BTreeMap<(WorldId, BranchId), BranchGenesis>>,
    intents: RwLock<BTreeMap<(WorldId, BranchId), Vec<IntentRecord>>>,
    undo_log: RwLock<BTreeMap<(WorldId, BranchId, String), MemUndoEntry>>,
    next_exec_seq: AtomicU64,
}

impl RenaPlugin for MemoryWorldStore {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.store.memory".into(),
            group: "storage".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Copy-on-Write in-memory WorldStore for microsecond speculative branching"
                .into(),
            capabilities: vec![
                "world-store".into(),
                "world-store:memory".into(),
                "cow-branch".into(),
            ],
            dependencies: Vec::new(),
        }
    }
}

impl MemoryWorldStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_exec_id(&self) -> String {
        let n = self.next_exec_seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("urn:rena:exec:mem-{n}")
    }

    fn commit_delta_internal(
        &self,
        expected_head: &HeadDigest,
        delta: &WorldDelta,
        meta: &StepReceiptMeta,
        appended_intents: &[IntentRecord],
    ) -> SpiResult<CommitReceipt> {
        let mut guard = self
            .branches
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let mut intents_guard = self
            .intents
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore intents lock poisoned".into()))?;
        let mut undo_guard = self
            .undo_log
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore undo lock poisoned".into()))?;

        let key = (delta.world_id.clone(), delta.branch_id.clone());
        let data = guard
            .get_mut(&key)
            .ok_or_else(|| SpiError::NotFound(format!("branch {}/{}", key.0, key.1)))?;
        if &data.head_digest != expected_head {
            return Err(SpiError::CasConflict {
                expected: expected_head.clone(),
                actual: data.head_digest.clone(),
            });
        }
        let pre_data = data.clone();
        let previous_head = data.head_digest.clone();
        data.apply_delta(delta)?;
        let new_head = data.head_digest.clone();
        let committed_time = data.current_time;

        let branch_intents = intents_guard.entry(key.clone()).or_default();
        let pre_intents = branch_intents.clone();
        let start_seq = branch_intents.last().map_or(1, |r| r.seq + 1);
        for (offset, mut stamped) in build_recorded_intents(delta, meta, appended_intents)
            .into_iter()
            .enumerate()
        {
            stamped.seq = start_seq + offset as u64;
            branch_intents.push(stamped);
        }

        let exec_id = self.alloc_exec_id();
        undo_guard.insert(
            (key.0, key.1, exec_id.clone()),
            MemUndoEntry {
                post_head: new_head.clone(),
                pre_data,
                pre_intents,
            },
        );
        Ok(CommitReceipt {
            world_id: delta.world_id.clone(),
            branch_id: delta.branch_id.clone(),
            previous_head,
            new_head,
            committed_time,
            events_committed: delta.events.len(),
            exec_id: Some(exec_id),
        })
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
        let parsed = parse_turtle_world(ttl_bytes)?;
        let mut data = MemBranchData::empty(&world_id, &branch_id, parsed.prefixes, mechanisms);
        for (s, p, o) in parsed.state_triples {
            data.insert_triple(s, p, o);
        }
        for (actor, assertions) in parsed.assertions_by_actor {
            data.cognition.insert(actor, assertions.into());
        }
        data.recompute_head();
        let head = data.head_digest.clone();
        let gates: Vec<_> = data.write_gates.values().cloned().collect();
        let gen = BranchGenesis::from_parts(
            data.current_time,
            data.triples.iter(),
            data.cognition.values().flatten(),
            &gates,
        );
        let mut guard = self
            .branches
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let mut gen_guard = self
            .genesis
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore genesis lock poisoned".into()))?;
        let mut intents_guard = self
            .intents
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore intents lock poisoned".into()))?;
        guard.insert((world_id.clone(), branch_id.clone()), data);
        gen_guard.insert((world_id.clone(), branch_id.clone()), gen);
        intents_guard.insert((world_id, branch_id), Vec::new());
        Ok(head)
    }

    pub fn overwrite_double_property(
        &self,
        world_id: &str,
        branch_id: &str,
        subject: &str,
        predicate: &str,
        value: f64,
    ) -> SpiResult<HeadDigest> {
        if !value.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "override property value must be finite, got {value}"
            )));
        }
        let mut guard = self
            .branches
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let data = guard
            .get_mut(&(world_id.to_string(), branch_id.to_string()))
            .ok_or_else(|| SpiError::NotFound(format!("branch {world_id}/{branch_id}")))?;
        let s = Term::NamedNode(NamedNode::new(data.prefixes.expand(subject)));
        let p = NamedNode::new(data.prefixes.expand(predicate));
        if let Some(existing) = data.by_sp.get(&(s.clone(), p.clone())).cloned() {
            for old_o in existing {
                data.remove_triple(&s, &p, &old_o);
            }
        }
        data.insert_triple(s, p, Term::Literal(double_literal(value)));
        data.recompute_head();
        Ok(data.head_digest.clone())
    }

    pub fn seed_raw_data(&self, data: MemBranchData) -> SpiResult<HeadDigest> {
        let mut d = data;
        d.recompute_head();
        let head = d.head_digest.clone();
        let gates: Vec<_> = d.write_gates.values().cloned().collect();
        let gen = BranchGenesis::from_parts(
            d.current_time,
            d.triples.iter(),
            d.cognition.values().flatten(),
            &gates,
        );
        let key = (d.world_id.clone(), d.branch_id.clone());
        let mut guard = self
            .branches
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let mut gen_guard = self
            .genesis
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore genesis lock poisoned".into()))?;
        let mut intents_guard = self
            .intents
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore intents lock poisoned".into()))?;
        guard.insert(key.clone(), d);
        gen_guard.insert(key.clone(), gen);
        intents_guard.insert(key, Vec::new());
        Ok(head)
    }

    pub fn set_mechanisms(
        &self,
        world_id: impl Into<String>,
        bundle: MechanismBundle,
    ) -> SpiResult<()> {
        let world_id = world_id.into();
        let shared = std::sync::Arc::new(bundle);
        let mut guard = self
            .branches
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        for ((w, _), data) in guard.iter_mut() {
            if w == &world_id {
                data.set_mechanisms_bundle(Some(std::sync::Arc::clone(&shared)));
            }
        }
        Ok(())
    }
}

impl WorldStore for MemoryWorldStore {
    fn snapshot(&self, world: &WorldId, branch: &BranchId) -> SpiResult<Box<dyn WorldView>> {
        let guard = self
            .branches
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let data = guard
            .get(&(world.clone(), branch.clone()))
            .ok_or_else(|| SpiError::NotFound(format!("branch {world}/{branch}")))?;
        Ok(Box::new(MemWorldView { data: data.clone() }))
    }

    fn fork_scratch(&self, view: &dyn WorldView) -> SpiResult<Box<dyn ScratchWorld>> {
        let guard = self
            .branches
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        if let Some(data) = guard.get(&(view.world_id().clone(), view.branch_id().clone())) {
            if &data.head_digest == view.head_digest() {
                return Ok(Box::new(MemScratchWorld::from_branch_data(data.clone())));
            }
        }
        let mut data = MemBranchData::empty(
            view.world_id(),
            view.branch_id(),
            view.prefixes().clone(),
            None,
        );
        data.mechanisms = view.mechanisms_arc();
        data.schema_digest = view.schema_digest();
        data.current_time = view.current_time();
        for Quad { s, p, o, .. } in view.state_quads() {
            data.insert_triple(s, p, o);
        }
        for (tid, st) in view.threshold_states() {
            data.thresholds.insert(tid, st);
        }
        for ev in view.events() {
            data.events.push_back(ev);
        }
        data.schema_quads = view.schema_quads();
        for wg in view.write_gates() {
            data.write_gates.insert(
                (wg.subject.clone(), wg.predicate.clone(), wg.object.clone()),
                wg,
            );
        }
        data.head_digest = view.head_digest().clone();
        Ok(Box::new(MemScratchWorld::from_branch_data(data)))
    }

    fn fork_branch(
        &self,
        world: &WorldId,
        from_branch: &BranchId,
        new_branch: &BranchId,
    ) -> SpiResult<HeadDigest> {
        let mut guard = self
            .branches
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let mut gen_guard = self
            .genesis
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore genesis lock poisoned".into()))?;
        let mut intents_guard = self
            .intents
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore intents lock poisoned".into()))?;
        let src = guard
            .get(&(world.clone(), from_branch.clone()))
            .ok_or_else(|| SpiError::NotFound(format!("source branch {world}/{from_branch}")))?;
        let src_head = src.head_digest.clone();
        let mut forked = src.clone();
        forked.branch_id = new_branch.clone();
        forked.parent_branch = Some(from_branch.clone());
        forked.fork_base_head = Some(src_head);
        forked.recompute_head();
        let head = forked.head_digest.clone();
        let parent_genesis = gen_guard
            .get(&(world.clone(), from_branch.clone()))
            .cloned()
            .unwrap_or_else(|| {
                let gates: Vec<_> = src.write_gates.values().cloned().collect();
                BranchGenesis::from_parts(
                    src.current_time,
                    src.triples.iter(),
                    src.cognition.values().flatten(),
                    &gates,
                )
            });
        let inherited_intents: Vec<IntentRecord> = intents_guard
            .get(&(world.clone(), from_branch.clone()))
            .into_iter()
            .flatten()
            .cloned()
            .map(|mut r| {
                r.inherited = true;
                r
            })
            .collect();
        guard.insert((world.clone(), new_branch.clone()), forked);
        gen_guard.insert((world.clone(), new_branch.clone()), parent_genesis);
        intents_guard.insert((world.clone(), new_branch.clone()), inherited_intents);
        Ok(head)
    }

    fn commit_cas(
        &self,
        expected_head: &HeadDigest,
        delta: &WorldDelta,
        receipt_meta: &StepReceiptMeta,
    ) -> SpiResult<CommitReceipt> {
        self.commit_delta_internal(expected_head, delta, receipt_meta, &[])
    }

    fn branch_lineage(&self, world: &WorldId, branch: &BranchId) -> SpiResult<BranchLineageInfo> {
        let guard = self
            .branches
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let data = guard
            .get(&(world.clone(), branch.clone()))
            .ok_or_else(|| SpiError::NotFound(format!("branch {world}/{branch}")))?;
        Ok(BranchLineageInfo {
            world_id: world.clone(),
            branch_id: branch.clone(),
            parent_branch: data.parent_branch.clone(),
            fork_base_head: data.fork_base_head.clone(),
            fork_base_snapshot_iri: None,
            current_head: data.head_digest.clone(),
            head_snapshot_iri: None,
        })
    }

    fn branch_intents(&self, world: &WorldId, branch: &BranchId) -> SpiResult<Vec<IntentRecord>> {
        let guard = self
            .branches
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        if !guard.contains_key(&(world.clone(), branch.clone())) {
            return Err(SpiError::NotFound(format!("branch {world}/{branch}")));
        }
        drop(guard);
        let intents_guard = self
            .intents
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore intents lock poisoned".into()))?;
        Ok(intents_guard
            .get(&(world.clone(), branch.clone()))
            .into_iter()
            .flatten()
            .filter(|r| !r.inherited)
            .cloned()
            .collect())
    }

    fn branch_replay_log(&self, world: &WorldId, branch: &BranchId) -> SpiResult<BranchReplayLog> {
        let guard = self
            .branches
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        if !guard.contains_key(&(world.clone(), branch.clone())) {
            return Err(SpiError::NotFound(format!("branch {world}/{branch}")));
        }
        drop(guard);
        let gen_guard = self
            .genesis
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore genesis lock poisoned".into()))?;
        let intents_guard = self
            .intents
            .read()
            .map_err(|_| SpiError::Storage("MemoryWorldStore intents lock poisoned".into()))?;
        Ok(BranchReplayLog {
            genesis: gen_guard.get(&(world.clone(), branch.clone())).cloned(),
            entries: intents_guard
                .get(&(world.clone(), branch.clone()))
                .cloned()
                .unwrap_or_default(),
        })
    }

    fn commit_envelope(
        &self,
        expected_head: &HeadDigest,
        envelope: &WorldCommitEnvelope,
    ) -> SpiResult<CommitReceipt> {
        if envelope.trigger_webhooks {
            return Err(SpiError::PolicyError(
                "world commit envelope forbids webhook emission (0 webhook invariant)".into(),
            ));
        }
        let single: Vec<IntentRecord> = envelope.intent.iter().cloned().collect();
        self.commit_delta_internal(
            expected_head,
            &envelope.delta,
            &envelope.receipt_meta,
            &single,
        )
    }

    fn commit_canonize(
        &self,
        expected_target_head: &HeadDigest,
        target_delta: &WorldDelta,
        meta: &StepReceiptMeta,
        _source_branch: &BranchId,
        _source_head: &HeadDigest,
        _source_snapshot_iri: Option<&str>,
        _strategy: CanonizeStrategy,
        appended_intents: &[IntentRecord],
        _anchored_at: Option<&str>,
    ) -> SpiResult<CommitReceipt> {
        self.commit_delta_internal(expected_target_head, target_delta, meta, appended_intents)
    }

    fn revert_commit(
        &self,
        world: &WorldId,
        branch: &BranchId,
        exec_id: &str,
        _actor: Option<&str>,
        _anchored_at: Option<&str>,
    ) -> SpiResult<RevertReceipt> {
        let mut guard = self
            .branches
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore lock poisoned".into()))?;
        let mut intents_guard = self
            .intents
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore intents lock poisoned".into()))?;
        let mut undo_guard = self
            .undo_log
            .write()
            .map_err(|_| SpiError::Storage("MemoryWorldStore undo lock poisoned".into()))?;

        let undo = undo_guard
            .get(&(world.clone(), branch.clone(), exec_id.to_string()))
            .ok_or_else(|| SpiError::NotFound(format!("commit exec_id '{exec_id}' not found")))?
            .clone();
        let data = guard
            .get_mut(&(world.clone(), branch.clone()))
            .ok_or_else(|| SpiError::NotFound(format!("branch {world}/{branch}")))?;
        if data.head_digest != undo.post_head {
            return Err(SpiError::RevertConflict(format!(
                "cannot revert '{exec_id}': branch {world}/{branch} moved from {} to {}",
                undo.post_head, data.head_digest
            )));
        }
        let pre_revert_data = data.clone();
        let previous_head = data.head_digest.clone();
        *data = undo.pre_data;
        let restored_head = data.head_digest.clone();
        let restored_time = data.current_time;

        let branch_intents = intents_guard
            .entry((world.clone(), branch.clone()))
            .or_default();
        let pre_revert_intents = branch_intents.clone();
        *branch_intents = undo.pre_intents;

        let revert_exec_id = self.alloc_exec_id();
        undo_guard.insert(
            (world.clone(), branch.clone(), revert_exec_id.clone()),
            MemUndoEntry {
                post_head: restored_head.clone(),
                pre_data: pre_revert_data,
                pre_intents: pre_revert_intents,
            },
        );
        Ok(RevertReceipt {
            world_id: world.clone(),
            branch_id: branch.clone(),
            reverted_exec_id: exec_id.to_string(),
            revert_exec_id,
            previous_head,
            restored_head,
            restored_time,
        })
    }
}
