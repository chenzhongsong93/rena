//! 统一逻辑只读快照视图 `CanonicalSnapshotView` 与 `OverlaySnapshotView`（`T-08, T-19`）。
//!
//! 职责：
//! - 单次 MVCC 原子采样 `Dataset::default_graph()`、逐图 `graph_generation()` 与 `snapshot_txid()`；
//! - `effective_state_generation` 仅取正典、open_facts/slots、活跃 schema 纪元与 control 图的最大世代，
//!   使 `urn:rena:lo:branches` 与 `urn:rena:lo:branch:{name}` 写操作零抖动正典只读缓存；
//! - 支持 `Canonical` 多命名图、`Branch` CoW 叠加层、`Overlay` 内存隔离覆盖层（Carbon A4）。

use crate::canonical_named_graphs;
use crate::schema_epoch_io::{
    read_authority_mode_explicit, read_canonical_graphs, read_control_state_from_graph,
};
pub use rena_lo_spi::OverlaySnapshotView;
use rena_lo_spi::{
    lo_branch_graph_iri, schema_epoch_graph_iri, AuthorityMode, LoError, LoRef, LoResult,
    LoSnapshotView, LO_BRANCHES_GRAPH, LO_CONTROL_GRAPH, LO_OPEN_FACTS_GRAPH, LO_OPEN_SLOTS_GRAPH,
    LO_SYS_BRANCH_ISOLATE_BASE, LO_SYS_REPLACES_PREDICATE_SLOT, LO_SYS_TOMBSTONE,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

fn graph_triple_cap_hint<G: Graph>(snap: &G) -> usize {
    snap.len()
}

/// 基于单次 MVCC 读快照构建的只读逻辑聚合视图（支持 Canonical / Branch）
#[derive(Debug, Clone)]
pub struct CanonicalSnapshotView {
    dataset_name: String,
    resolved_ref: LoRef,
    dataset_incarnation: usize,
    dataset_generation: u64,
    effective_state_generation: u64,
    graph_generations: BTreeMap<String, u64>,
    authority_mode: AuthorityMode,
    cursor: u64,
    active_epoch: u64,
    canonical_quads: Vec<Quad>,
    open_fact_quads: Vec<Quad>,
    open_slot_quads: Vec<Quad>,
    canonical_set: OnceLock<HashSet<(Term, NamedNode, Term)>>,
    open_fact_set: HashSet<(Term, NamedNode, Term)>,
    delta_adds: Vec<Quad>,
}

impl CanonicalSnapshotView {
    /// 对给定 `Dataset` 执行单快照原子采样并构建 `CanonicalSnapshotView`
    #[allow(clippy::too_many_arguments)]
    pub fn capture<D: Dataset>(
        dataset: &D,
        dataset_name: impl Into<String>,
        dataset_incarnation: usize,
        cursor: u64,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Self> {
        Self::capture_with_options(
            dataset,
            dataset_name,
            dataset_incarnation,
            cursor,
            None,
            None,
            None,
            overlay_adds,
            overlay_deletes,
        )
    }

    /// 扩展采集入口：校验逐图期望世代并支持叠加 CoW Branch / Ephemeral Overlay
    #[allow(clippy::too_many_arguments)]
    pub fn capture_with_options<D: Dataset>(
        dataset: &D,
        dataset_name: impl Into<String>,
        dataset_incarnation: usize,
        cursor: u64,
        expected_generations: Option<&BTreeMap<String, u64>>,
        branch: Option<(&str, Option<&str>)>,
        ephemeral_overlay_id: Option<&str>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Self> {
        let snap = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(format!("capture snapshot failed: {e}")))?;
        let ds_ver = dataset.committed_version();
        Self::from_mvcc_graph(
            &snap,
            ds_ver,
            dataset_name,
            dataset_incarnation,
            cursor,
            expected_generations,
            branch,
            ephemeral_overlay_id,
            overlay_adds,
            overlay_deletes,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn capture_filtered<D: Dataset>(
        dataset: &D,
        dataset_name: impl Into<String>,
        dataset_incarnation: usize,
        cursor: u64,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
        graph_visible: Option<&dyn Fn(Option<&str>) -> bool>,
    ) -> LoResult<Self> {
        let snap = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(format!("capture snapshot failed: {e}")))?;
        Self::from_mvcc_graph_filtered(
            &snap,
            dataset.committed_version(),
            dataset_name,
            dataset_incarnation,
            cursor,
            None,
            None,
            None,
            overlay_adds,
            overlay_deletes,
            graph_visible,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_mvcc_graph<G: Graph>(
        snap: &G,
        fallback_ds_version: Option<u64>,
        dataset_name: impl Into<String>,
        dataset_incarnation: usize,
        cursor: u64,
        expected_generations: Option<&BTreeMap<String, u64>>,
        branch: Option<(&str, Option<&str>)>,
        ephemeral_overlay_id: Option<&str>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Self> {
        Self::from_mvcc_graph_filtered(
            snap,
            fallback_ds_version,
            dataset_name,
            dataset_incarnation,
            cursor,
            expected_generations,
            branch,
            ephemeral_overlay_id,
            overlay_adds,
            overlay_deletes,
            None,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn from_mvcc_graph_filtered<G: Graph>(
        snap: &G,
        fallback_ds_version: Option<u64>,
        dataset_name: impl Into<String>,
        dataset_incarnation: usize,
        cursor: u64,
        expected_generations: Option<&BTreeMap<String, u64>>,
        branch: Option<(&str, Option<&str>)>,
        ephemeral_overlay_id: Option<&str>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
        graph_visible: Option<&dyn Fn(Option<&str>) -> bool>,
    ) -> LoResult<Self> {
        let dataset_name = dataset_name.into();
        let ds_gen = snap.snapshot_txid().or(fallback_ds_version).unwrap_or(0);

        let active_epoch = read_control_state_from_graph(snap)?.map_or(0, |(ep, _)| ep);
        let authority_mode = read_authority_mode_explicit(snap)?.unwrap_or(AuthorityMode::Upstream);
        let declared_graphs = read_canonical_graphs(snap);

        let mut delete_set: HashSet<(Term, NamedNode, Term)> = overlay_deletes
            .unwrap_or(&[])
            .iter()
            .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
            .collect();

        // 若目标为 Branch，提前收集 CoW 分支图中的 tombstone、槽位遮蔽与 isolate_base
        let mut branch_adds = Vec::new();
        let mut branch_gen = 0u64;
        let mut slot_masks: HashSet<(Term, NamedNode)> = HashSet::new();
        let mut isolate_base = false;
        if let Some((branch_name, expected_head)) = branch {
            let b_iri = lo_branch_graph_iri(branch_name);
            let b_nn = NamedNode::new(&b_iri);
            branch_gen = snap.graph_generation(Some(&b_nn)).unwrap_or(ds_gen);
            if let Some(exp_h) = expected_head {
                let actual_h = format!("branch:{branch_name}:{branch_gen}");
                if exp_h != actual_h && exp_h != branch_gen.to_string() {
                    return Err(LoError::Structured {
                        status: 409,
                        code: "ref_generation_mismatch".into(),
                        message: format!("branch '{branch_name}' head mismatch"),
                        details: serde_json::json!({
                            "pointer": "/ref/head",
                            "expected": exp_h,
                            "actual": actual_h,
                        }),
                    });
                }
            }
            let br_meta_g = NamedNode::new(LO_BRANCHES_GRAPH);
            let br_subj = Term::NamedNode(NamedNode::new(&b_iri));
            let iso_p = NamedNode::new(LO_SYS_BRANCH_ISOLATE_BASE);
            isolate_base = snap
                .quads_in_graph(&br_meta_g, Some(&br_subj), Some(&iso_p), None)
                .any(|q| matches!(&q.o, Term::Literal(l) if l.lexical == "true"));
            for q in snap.quads_in_graph(&b_nn, None, None, None) {
                if q.p.0 == LO_SYS_TOMBSTONE {
                    if let (Term::Triple(tt), _) | (_, Term::Triple(tt)) = (&q.o, &q.s) {
                        delete_set.insert((tt.s().clone(), tt.p.clone(), tt.o().clone()));
                    }
                } else if q.p.0 == LO_SYS_REPLACES_PREDICATE_SLOT {
                    if let (Term::Triple(tt), _) | (_, Term::Triple(tt)) = (&q.o, &q.s) {
                        slot_masks.insert((tt.s().clone(), tt.p.clone()));
                    }
                } else {
                    branch_adds.push(Quad::triple(q.s, q.p, q.o));
                }
            }
        }

        let estimated = graph_triple_cap_hint(snap);
        let mut canonical_quads = Vec::with_capacity(estimated);
        let mut graph_generations: BTreeMap<String, u64> = BTreeMap::new();
        let has_dels = !delete_set.is_empty() || !slot_masks.is_empty();
        let mut push_canon = |q: Quad| {
            let masked = !slot_masks.is_empty() && slot_masks.contains(&(q.s.clone(), q.p.clone()));
            if !has_dels
                || (!masked && !delete_set.contains(&(q.s.clone(), q.p.clone(), q.o.clone())))
            {
                canonical_quads.push(Quad::triple(q.s, q.p, q.o));
            }
        };
        let def_gen = snap.graph_generation(None).unwrap_or(ds_gen);
        let mut max_effective_gen = 0u64;
        if !isolate_base && graph_visible.is_none_or(|f| f(None)) {
            for q in snap.quads(None, None, None) {
                push_canon(q);
            }
            graph_generations.insert("default".to_string(), def_gen);
            max_effective_gen = def_gen;
        }

        if !isolate_base {
            for gn in canonical_named_graphs(snap, &declared_graphs) {
                if !graph_visible.is_none_or(|f| f(Some(&gn.0))) {
                    continue;
                }
                let gg = snap.graph_generation(Some(&gn)).unwrap_or(ds_gen);
                max_effective_gen = max_effective_gen.max(gg);
                graph_generations.insert(gn.0.clone(), gg);
                for q in snap.quads_in_graph(&gn, None, None, None) {
                    push_canon(q);
                }
            }
        }

        if let Some(exp_map) = expected_generations {
            for (g_key, &exp_val) in exp_map {
                let actual = graph_generations.get(g_key).copied();
                if actual != Some(exp_val) {
                    return Err(LoError::Structured {
                        status: 409,
                        code: "ref_generation_mismatch".into(),
                        message: format!(
                            "expected generation {exp_val} for graph '{g_key}', got {actual:?}"
                        ),
                        details: serde_json::json!({ "pointer": "/ref/generations", "graph": g_key, "expected": exp_val, "actual": actual }),
                    });
                }
            }
        }

        let mut delta_adds = Vec::new();
        for q in branch_adds {
            delta_adds.push(q.clone());
            canonical_quads.push(q);
        }
        if let Some(adds) = overlay_adds {
            for q in adds {
                let tq = Quad::triple(q.s.clone(), q.p.clone(), q.o.clone());
                delta_adds.push(tq.clone());
                canonical_quads.push(tq);
            }
        }
        let mut seen = HashSet::with_capacity(canonical_quads.len());
        let keep: Vec<bool> = canonical_quads
            .iter()
            .map(|q| seen.insert((&q.s, &q.p, &q.o)))
            .collect();
        drop(seen);
        let mut it = keep.into_iter();
        canonical_quads.retain(|_| it.next().unwrap_or(false));

        let (open_facts_nn, open_slots_nn) = (
            NamedNode::new(LO_OPEN_FACTS_GRAPH),
            NamedNode::new(LO_OPEN_SLOTS_GRAPH),
        );
        for gn in [
            &open_facts_nn,
            &open_slots_nn,
            &NamedNode::new(LO_CONTROL_GRAPH),
        ] {
            max_effective_gen =
                max_effective_gen.max(snap.graph_generation(Some(gn)).unwrap_or(ds_gen));
        }
        if active_epoch > 0 {
            let ep_nn = NamedNode::new(schema_epoch_graph_iri(active_epoch));
            max_effective_gen =
                max_effective_gen.max(snap.graph_generation(Some(&ep_nn)).unwrap_or(ds_gen));
        }

        let mut open_fact_quads = Vec::new();
        let mut open_fact_set = HashSet::new();
        for q in snap.quads_in_graph(&open_facts_nn, None, None, None) {
            let key = (q.s.clone(), q.p.clone(), q.o.clone());
            if !delete_set.contains(&key) && open_fact_set.insert(key) {
                open_fact_quads.push(Quad::triple(q.s, q.p, q.o));
            }
        }
        let open_slot_quads: Vec<Quad> = snap
            .quads_in_graph(&open_slots_nn, None, None, None)
            .map(|q| Quad::triple(q.s, q.p, q.o))
            .collect();

        if let Some((b_name, _)) = branch {
            max_effective_gen = max_effective_gen.max(branch_gen);
            graph_generations.insert(format!("branch:{b_name}"), branch_gen);
        }

        let has_delta = overlay_adds.is_some_and(|a| !a.is_empty())
            || overlay_deletes.is_some_and(|d| !d.is_empty());
        let resolved_ref = if let Some(ov_id) = ephemeral_overlay_id {
            LoRef::Overlay {
                id: ov_id.to_string(),
            }
        } else if has_delta {
            LoRef::Overlay {
                id: "ephemeral".to_string(),
            }
        } else if let Some((b_name, _)) = branch {
            LoRef::Branch {
                name: b_name.to_string(),
                head: Some(format!("branch:{b_name}:{branch_gen}")),
            }
        } else {
            LoRef::Canonical {
                generations: Some(graph_generations.clone()),
            }
        };

        Ok(Self {
            dataset_name,
            resolved_ref,
            dataset_incarnation,
            dataset_generation: ds_gen,
            effective_state_generation: max_effective_gen,
            graph_generations,
            authority_mode,
            cursor,
            active_epoch,
            canonical_quads,
            open_fact_quads,
            open_slot_quads,
            canonical_set: OnceLock::new(),
            open_fact_set,
            delta_adds,
        })
    }

    fn canonical_set(&self) -> &HashSet<(Term, NamedNode, Term)> {
        self.canonical_set.get_or_init(|| {
            self.canonical_quads
                .iter()
                .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
                .collect()
        })
    }

    pub fn canonical_quads_slice(&self) -> &[Quad] {
        &self.canonical_quads
    }
    pub fn open_fact_quads_slice(&self) -> &[Quad] {
        &self.open_fact_quads
    }
    pub fn quad_key_str(q: &Quad) -> String {
        format!("{:?}|{:?}|{:?}", q.s, q.p, q.o)
    }
}

fn quad_matches(q: &Quad, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> bool {
    s.is_none_or(|sv| &q.s == sv) && p.is_none_or(|pv| &q.p == pv) && o.is_none_or(|ov| &q.o == ov)
}

impl LoSnapshotView for CanonicalSnapshotView {
    fn dataset_name(&self) -> &str {
        &self.dataset_name
    }
    fn resolved_ref(&self) -> &LoRef {
        &self.resolved_ref
    }
    fn dataset_incarnation(&self) -> usize {
        self.dataset_incarnation
    }
    fn dataset_generation(&self) -> u64 {
        self.dataset_generation
    }
    fn effective_state_generation(&self) -> u64 {
        self.effective_state_generation
    }
    fn graph_generations(&self) -> &BTreeMap<String, u64> {
        &self.graph_generations
    }
    fn authority_mode(&self) -> AuthorityMode {
        self.authority_mode
    }
    fn cursor(&self) -> u64 {
        self.cursor
    }
    fn active_epoch(&self) -> u64 {
        self.active_epoch
    }
    fn visit_merged_quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        include_open_facts: bool,
        visitor: &mut dyn FnMut(&Quad) -> bool,
    ) {
        for q in &self.canonical_quads {
            if quad_matches(q, s, p, o) && !visitor(q) {
                return;
            }
        }
        if include_open_facts && !self.open_fact_quads.is_empty() {
            let cset = self.canonical_set();
            for q in &self.open_fact_quads {
                if !cset.contains(&(q.s.clone(), q.p.clone(), q.o.clone()))
                    && quad_matches(q, s, p, o)
                    && !visitor(q)
                {
                    return;
                }
            }
        }
    }
    fn merged_quads_borrowed(&self, include_open_facts: bool) -> Option<&[Quad]> {
        (!include_open_facts || self.open_fact_quads.is_empty()).then_some(&self.canonical_quads)
    }
    fn visit_open_facts(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        for q in &self.open_fact_quads {
            if !visitor(q) {
                return;
            }
        }
    }
    fn visit_open_slots(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        for q in &self.open_slot_quads {
            if !visitor(q) {
                return;
            }
        }
    }
    fn visit_delta_adds(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        for q in &self.delta_adds {
            if !visitor(q) {
                return;
            }
        }
    }
    fn contains_triple(&self, s: &Term, p: &NamedNode, o: &Term, include_open_facts: bool) -> bool {
        let key = (s.clone(), p.clone(), o.clone());
        self.canonical_set().contains(&key)
            || (include_open_facts && self.open_fact_set.contains(&key))
    }
}
