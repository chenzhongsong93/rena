//! 统一 `Ref` 只读解析器与钉扎分支基态隔离视图（从 `runtime.rs` 拆分以守单文件 `<= 600` 行红线）。

use crate::branch_store::{apply_delta_in_memory_vecs, branch_head_string, read_branch_meta};
use crate::runtime::DatasetLoRuntime;
use rena_lo_engine::CanonicalSnapshotView;
use rena_lo_ops::{CompiledLoSnapshotFilter, RlsFilteredLoSnapshotView};
use rena_lo_spi::{
    lo_branch_graph_iri, lo_conflict_err, now_epoch_ms, AuthorityMode, LoError, LoRef, LoResult,
    LoSnapshotView, OverlaySnapshotView, RefResolverReadPort, LO_SYS_REPLACES_PREDICATE_SLOT,
    LO_SYS_TOMBSTONE,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, StorageError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// 包装固定于 `SnapshotTicket` 基态之上的分支视图（保留 Branch `resolved_ref` 与实时 `branch_gen`）。
pub struct PinnedBranchSnapshotView {
    inner: CanonicalSnapshotView,
    resolved_ref: LoRef,
    effective_state_gen: u64,
    graph_generations: BTreeMap<String, u64>,
    delta_adds: Vec<Quad>,
}

impl LoSnapshotView for PinnedBranchSnapshotView {
    fn dataset_name(&self) -> &str {
        self.inner.dataset_name()
    }
    fn resolved_ref(&self) -> &LoRef {
        &self.resolved_ref
    }
    fn dataset_incarnation(&self) -> usize {
        self.inner.dataset_incarnation()
    }
    fn dataset_generation(&self) -> u64 {
        self.inner.dataset_generation()
    }
    fn effective_state_generation(&self) -> u64 {
        self.effective_state_gen
    }
    fn graph_generations(&self) -> &BTreeMap<String, u64> {
        &self.graph_generations
    }
    fn authority_mode(&self) -> AuthorityMode {
        self.inner.authority_mode()
    }
    fn cursor(&self) -> u64 {
        self.inner.cursor()
    }
    fn active_epoch(&self) -> u64 {
        self.inner.active_epoch()
    }
    fn visit_merged_quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        include_open_facts: bool,
        visitor: &mut dyn FnMut(&Quad) -> bool,
    ) {
        self.inner
            .visit_merged_quads(s, p, o, include_open_facts, visitor);
    }
    fn merged_quads_borrowed(&self, include_open_facts: bool) -> Option<&[Quad]> {
        self.inner.merged_quads_borrowed(include_open_facts)
    }
    fn visit_open_facts(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        self.inner.visit_open_facts(visitor);
    }
    fn visit_open_slots(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        self.inner.visit_open_slots(visitor);
    }
    fn visit_delta_adds(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        for q in &self.delta_adds {
            if !visitor(q) {
                return;
            }
        }
    }
    fn contains_triple(&self, s: &Term, p: &NamedNode, o: &Term, include_open_facts: bool) -> bool {
        self.inner.contains_triple(s, p, o, include_open_facts)
    }
}

/// 统一 `Ref` 只读解析器（实现 `RefResolverReadPort`）
pub struct DatasetRefResolver<'a, D: Dataset> {
    pub dataset: &'a D,
    pub runtime: &'a DatasetLoRuntime,
    pub dataset_incarnation: usize,
    pub default_cursor: u64,
}

impl<'a, D: Dataset + Send + Sync> DatasetRefResolver<'a, D> {
    #[allow(clippy::too_many_arguments)]
    fn resolve_with_depth(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor: u64,
        extra_adds: Option<&[Quad]>,
        extra_deletes: Option<&[Quad]>,
        visited_overlays: &mut BTreeSet<String>,
        gf: Option<&CompiledLoSnapshotFilter>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        let vis = |g: Option<&str>| gf.is_none_or(|f| f.is_graph_visible_raw(g));
        let vis_opt = gf.map(|_| &vis as &dyn Fn(Option<&str>) -> bool);
        match target_ref {
            LoRef::Canonical { generations } => {
                let snap = self
                    .dataset
                    .default_graph()
                    .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
                let view = CanonicalSnapshotView::from_mvcc_graph_filtered(
                    &snap,
                    self.dataset.committed_version(),
                    dataset,
                    self.dataset_incarnation,
                    cursor,
                    generations.as_ref(),
                    None,
                    None,
                    extra_adds,
                    extra_deletes,
                    vis_opt,
                )?;
                Ok(Arc::new(view))
            }
            LoRef::Branch { name, head } => self.resolve_branch(
                dataset,
                name,
                head.as_deref(),
                cursor,
                extra_adds,
                extra_deletes,
                vis_opt,
            ),
            LoRef::Overlay { id } => self.resolve_overlay(
                dataset,
                id,
                cursor,
                extra_adds,
                extra_deletes,
                visited_overlays,
                gf,
                vis_opt,
            ),
        }
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn resolve_branch(
        &self,
        dataset: &str,
        name: &str,
        expected_head: Option<&str>,
        cursor: u64,
        extra_adds: Option<&[Quad]>,
        extra_deletes: Option<&[Quad]>,
        vis_opt: Option<&dyn Fn(Option<&str>) -> bool>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        let snap = self
            .dataset
            .default_graph()
            .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
        let meta = read_branch_meta(&snap, name)?;
        let now = now_epoch_ms();
        let Some(meta) = meta else {
            if self.runtime.is_tombstoned(name)?
                || self.runtime.is_tombstoned(&format!("branch:{name}"))?
            {
                return Err(lo_conflict_err(
                    "ref_expired",
                    format!("branch '{name}' has expired and been reclaimed"),
                    "/ref",
                ));
            }
            return Err(LoError::NotFound(format!("branch '{name}' not found")));
        };
        if meta.expires_at_ms.is_some_and(|exp| exp <= now) {
            return Err(lo_conflict_err(
                "ref_expired",
                format!("branch '{name}' has expired"),
                "/ref",
            ));
        }
        let ds_ver = self.dataset.committed_version();
        let ds_gen = snap.snapshot_txid().or(ds_ver).unwrap_or(0);
        let b_nn = NamedNode::new(lo_branch_graph_iri(name));
        let live_branch_gen = snap.graph_generation(Some(&b_nn)).unwrap_or(ds_gen);
        let actual_h = format!("branch:{name}:{live_branch_gen}");
        if let Some(exp_h) = expected_head {
            if exp_h != actual_h && exp_h != live_branch_gen.to_string() {
                return Err(LoError::Structured {
                    status: 409,
                    code: "ref_generation_mismatch".into(),
                    message: format!("branch '{name}' head mismatch"),
                    details: serde_json::json!({
                        "pointer": "/ref/head",
                        "expected": exp_h,
                        "actual": actual_h,
                    }),
                });
            }
        }
        let _ = branch_head_string(&snap, &meta);

        // 对非 isolate_base 且持有效 SnapshotTicket 钉扎的分支，基于钉扎快照叠加实时分支增量，避免正典并发推进污染分支基态。
        if !meta.isolate_base {
            if let Some(tid) = self.runtime.branch_pin_ticket(name) {
                if let Ok(pinned_g) = self.dataset.read_pinned(tid) {
                    let mut branch_adds = Vec::new();
                    let mut eff_deletes: Vec<Quad> = extra_deletes.unwrap_or(&[]).to_vec();
                    let mut slot_masks: BTreeSet<(Term, NamedNode)> = BTreeSet::new();
                    for q in snap.quads_in_graph(&b_nn, None, None, None) {
                        if q.p.0 == LO_SYS_TOMBSTONE {
                            if let (Term::Triple(tt), _) | (_, Term::Triple(tt)) = (&q.o, &q.s) {
                                eff_deletes.push(Quad::triple(
                                    tt.s().clone(),
                                    tt.p.clone(),
                                    tt.o().clone(),
                                ));
                            }
                        } else if q.p.0 == LO_SYS_REPLACES_PREDICATE_SLOT {
                            if let (Term::Triple(tt), _) | (_, Term::Triple(tt)) = (&q.o, &q.s) {
                                slot_masks.insert((tt.s().clone(), tt.p.clone()));
                            }
                        } else {
                            branch_adds.push(Quad::triple(q.s, q.p, q.o));
                        }
                    }
                    if !slot_masks.is_empty() {
                        for (s, p) in &slot_masks {
                            for pq in pinned_g.quads(Some(s), Some(p), None) {
                                eff_deletes.push(Quad::triple(pq.s, pq.p, pq.o));
                            }
                            for ng in pinned_g.named_graphs() {
                                if !ng.0.starts_with("urn:rena:lo:")
                                    && !ng.0.starts_with("urn:rena:sys:")
                                {
                                    for pq in pinned_g.quads_in_graph(&ng, Some(s), Some(p), None) {
                                        eff_deletes.push(Quad::triple(pq.s, pq.p, pq.o));
                                    }
                                }
                            }
                        }
                    }
                    let mut merged_adds = branch_adds.clone();
                    if let Some(ea) = extra_adds {
                        merged_adds.extend(ea.iter().cloned());
                    }
                    let base = CanonicalSnapshotView::from_mvcc_graph_filtered(
                        &pinned_g,
                        None,
                        dataset,
                        self.dataset_incarnation,
                        cursor,
                        None,
                        None,
                        None,
                        Some(&merged_adds),
                        Some(&eff_deletes),
                        vis_opt,
                    )?;
                    let mut graph_generations = base.graph_generations().clone();
                    graph_generations.insert(format!("branch:{name}"), live_branch_gen);
                    let eff_gen = base.effective_state_generation().max(live_branch_gen);
                    return Ok(Arc::new(PinnedBranchSnapshotView {
                        inner: base,
                        resolved_ref: LoRef::Branch {
                            name: name.to_string(),
                            head: Some(actual_h),
                        },
                        effective_state_gen: eff_gen,
                        graph_generations,
                        delta_adds: branch_adds,
                    }));
                }
            }
        }

        let view = CanonicalSnapshotView::from_mvcc_graph_filtered(
            &snap,
            ds_ver,
            dataset,
            self.dataset_incarnation,
            cursor,
            None,
            Some((name, expected_head)),
            None,
            extra_adds,
            extra_deletes,
            vis_opt,
        )?;
        Ok(Arc::new(view))
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn resolve_overlay(
        &self,
        dataset: &str,
        id: &str,
        cursor: u64,
        extra_adds: Option<&[Quad]>,
        extra_deletes: Option<&[Quad]>,
        visited_overlays: &mut BTreeSet<String>,
        gf: Option<&CompiledLoSnapshotFilter>,
        vis_opt: Option<&dyn Fn(Option<&str>) -> bool>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        if !visited_overlays.insert(id.to_string()) {
            return Err(LoError::Internal(format!(
                "cyclic overlay base reference detected on '{id}'"
            )));
        }
        let now = now_epoch_ms();
        let (expired_found, live_tuple) = {
            let guard = self
                .runtime
                .overlays
                .read()
                .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
            match guard.get(id) {
                Some(rec) if rec.expires_at_ms <= now => (true, None),
                Some(rec) => (
                    false,
                    Some((
                        rec.base_ref.clone(),
                        rec.adds.clone(),
                        rec.deletes.clone(),
                        rec.pinned_ticket_id,
                    )),
                ),
                None => (false, None),
            }
        };
        if expired_found {
            let removed = {
                let mut guard = self
                    .runtime
                    .overlays
                    .write()
                    .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
                guard.remove(id)
            };
            if let Some(rec) = removed {
                self.runtime
                    .record_tombstones(&[id.to_string(), format!("overlay:{id}")])?;
                drop(rec);
            }
            return Err(lo_conflict_err(
                "ref_expired",
                format!("overlay '{id}' has expired"),
                "/ref",
            ));
        }
        let Some((base_ref, mut adds, mut deletes, pinned_ticket_id)) = live_tuple else {
            if self.runtime.is_tombstoned(id)?
                || self.runtime.is_tombstoned(&format!("overlay:{id}"))?
            {
                return Err(lo_conflict_err(
                    "ref_expired",
                    format!("overlay '{id}' has expired and been reclaimed"),
                    "/ref",
                ));
            }
            return Err(LoError::NotFound(format!("overlay '{id}' not found")));
        };

        let base_snap = match (&base_ref, pinned_ticket_id) {
            (LoRef::Canonical { generations }, Some(tid)) => match self.dataset.read_pinned(tid) {
                Ok(pinned_g) => Arc::new(CanonicalSnapshotView::from_mvcc_graph_filtered(
                    &pinned_g,
                    None,
                    dataset,
                    self.dataset_incarnation,
                    cursor,
                    generations.as_ref(),
                    None,
                    None,
                    None,
                    None,
                    vis_opt,
                )?) as Arc<dyn LoSnapshotView>,
                Err(StorageError::Unsupported | StorageError::PinnedTicketNotFound(_)) => self
                    .resolve_with_depth(
                        dataset,
                        &base_ref,
                        cursor,
                        None,
                        None,
                        visited_overlays,
                        gf,
                    )?,
                Err(err) => {
                    return Err(LoError::Storage(format!(
                        "read pinned snapshot {tid} failed: {err}"
                    )))
                }
            },
            _ => self.resolve_with_depth(
                dataset,
                &base_ref,
                cursor,
                None,
                None,
                visited_overlays,
                gf,
            )?,
        };
        if extra_adds.is_some_and(|a| !a.is_empty()) || extra_deletes.is_some_and(|d| !d.is_empty())
        {
            apply_delta_in_memory_vecs(
                &mut adds,
                &mut deletes,
                extra_adds.unwrap_or(&[]),
                extra_deletes.unwrap_or(&[]),
            );
        }
        let ov = OverlaySnapshotView::new(base_snap, id.to_string(), adds, &deletes, Some(cursor));
        Ok(Arc::new(ov))
    }
}

impl<D: Dataset + Send + Sync> DatasetRefResolver<'_, D> {
    pub fn resolve_read_with_filter(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor_override: Option<u64>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
        filter: Option<&CompiledLoSnapshotFilter>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        let mut visited = BTreeSet::new();
        self.resolve_with_depth(
            dataset,
            target_ref,
            cursor_override.unwrap_or(self.default_cursor),
            overlay_adds,
            overlay_deletes,
            &mut visited,
            filter,
        )
    }
}

impl<D: Dataset + Send + Sync> RefResolverReadPort for DatasetRefResolver<'_, D> {
    fn resolve_read(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor_override: Option<u64>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        self.resolve_read_with_filter(
            dataset,
            target_ref,
            cursor_override,
            overlay_adds,
            overlay_deletes,
            None,
        )
    }
}

/// 包装 `DatasetRefResolver`，在命名图采样前与四元组输出前双重执行 Mandatory RLS。
pub struct RlsDatasetRefResolver<'a, D: Dataset> {
    pub inner: DatasetRefResolver<'a, D>,
    pub filter: Option<Arc<CompiledLoSnapshotFilter>>,
}

impl<D: Dataset + Send + Sync> RefResolverReadPort for RlsDatasetRefResolver<'_, D> {
    fn resolve_read(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor_override: Option<u64>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        if let (Some(f), LoRef::Branch { name, .. }) = (&self.filter, target_ref) {
            if !f.is_branch_visible(name) {
                return Err(LoError::NotFound(format!("branch '{name}' not found")));
            }
        }
        let base = self.inner.resolve_read_with_filter(
            dataset,
            target_ref,
            cursor_override,
            overlay_adds,
            overlay_deletes,
            self.filter.as_deref(),
        )?;
        Ok(match &self.filter {
            Some(f) => Arc::new(RlsFilteredLoSnapshotView::new(base, Arc::clone(f))),
            None => base,
        })
    }
}
