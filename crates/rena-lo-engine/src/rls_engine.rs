//! Living Ontology Mandatory Marking / RLS 引擎（实现 L1 `RowSecurityFilterPort`）。
use crate::canonical_snapshot::CanonicalSnapshotView;
use crate::{tx_insert_quad, CONTROL_SUBJECT};
use rena_lo_ops::{
    apply_markings_patch, check_markings_gen_match, check_markings_precondition,
    compile_marking_policy, extract_marking_policy_dto, markings_control_entries,
    markings_rules_to_quads, validate_marking_rules, vis_class_hash, CompiledLoSnapshotFilter,
    LO_RDF_REIFIES_FILTER,
};
pub use rena_lo_ops::{
    parse_markings_patch_value, parse_markings_put_value, RlsFilteredLoSnapshotView,
};
use rena_lo_spi::rls::{
    CompiledMarkingPolicyData, MarkingRuleDto, MarkingsPatchRequestDto, MarkingsPolicyResponseDto,
    MarkingsPutRequestDto,
};
use rena_lo_spi::{
    lo_bad_req, CasTarget, LoError, LoRef, LoResult, LoSnapshotView, LoWriteGate, LO_CONTROL_GRAPH,
    LO_MARKINGS_GRAPH,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self, QueryForm};
use rena_sparql::exec::{execute_query_with_config, ExecConfig, QueryResult};
use rena_sparql::parser::{parse_query_with_version, SparqlVersionProfile};
use rena_sparql::results::{to_ask_json, to_select_json};
use rena_storage::rls::{
    CompiledSnapshotFilter, PrincipalMarkings, RlsFilteredDataset, RlsPrincipalTier, RlsReadPlan,
    RowSecurityFilterPort,
};
use rena_storage::{Dataset, Graph, MemoryDataset, StorageError, WriteTx};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

struct CachedPolicy {
    ctrl_gen: u64,
    mk_gen: u64,
    policy: Arc<CompiledMarkingPolicyData>,
}
struct CachedBaseSnap {
    state_gen: u64,
    snap: Arc<CanonicalSnapshotView>,
}
type DsKey = (usize, String);
type PolicyResult = LoResult<(bool, Option<String>, Vec<MarkingRuleDto>, u64)>;

fn storage_err(e: impl std::fmt::Display) -> LoError {
    LoError::Storage(e.to_string())
}

/// 实现 `rena_storage::rls::CompiledSnapshotFilter` 的适配器。
pub struct EngineFilterAdapter(pub Arc<CompiledLoSnapshotFilter>);
impl CompiledSnapshotFilter for EngineFilterAdapter {
    fn is_graph_visible(&self, g: Option<&str>) -> bool {
        self.0.is_graph_visible(g)
    }
    fn is_graph_uniformly_visible(&self, g: Option<&str>) -> bool {
        self.0.is_graph_uniformly_visible(g)
    }
    fn is_quad_visible(&self, g: Option<&str>, q: &Quad) -> bool {
        self.0.is_quad_visible(g, q)
    }
}

/// 纯同步 RowSecurityEngine：策略缓存、共享基快照与 `/lo/admin/markings` 写入。
#[derive(Default)]
pub struct RowSecurityEngine {
    policy_cache: RwLock<BTreeMap<DsKey, CachedPolicy>>,
    base_snap_cache: RwLock<BTreeMap<(usize, String, u64), CachedBaseSnap>>,
    write_gates: RwLock<BTreeMap<DsKey, Arc<LoWriteGate>>>,
}

impl RowSecurityEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn evict_dataset(&self, ds: &str) {
        if let Ok(mut g) = self.policy_cache.write() {
            g.retain(|(_, n), _| n != ds);
        }
        if let Ok(mut g) = self.base_snap_cache.write() {
            g.retain(|(_, n, _), _| n != ds);
        }
        if let Ok(mut g) = self.write_gates.write() {
            g.retain(|(_, n), _| n != ds);
        }
    }

    fn gate(&self, inc: usize, ds: &str) -> Arc<LoWriteGate> {
        let key = (inc, ds.to_string());
        if let Some(v) = self
            .write_gates
            .read()
            .ok()
            .and_then(|g| g.get(&key).cloned())
        {
            return v;
        }
        let mut g = self.write_gates.write().unwrap_or_else(|e| e.into_inner());
        Arc::clone(g.entry(key).or_default())
    }

    pub fn compile_policy_for_graph(
        &self,
        snap: &dyn Graph,
        inc: usize,
        ds: &str,
    ) -> LoResult<Arc<CompiledMarkingPolicyData>> {
        let (cn, mn) = (
            NamedNode::new(LO_CONTROL_GRAPH),
            NamedNode::new(LO_MARKINGS_GRAPH),
        );
        let cg_opt = snap.graph_generation(Some(&cn));
        let mg_opt = snap.graph_generation(Some(&mn));
        let key = (inc, ds.to_string());
        if let (Some(cg), Some(mg)) = (cg_opt, mg_opt) {
            if let Some(hit) = self.policy_cache.read().ok().and_then(|c| {
                c.get(&key)
                    .filter(|h| h.ctrl_gen == cg && h.mk_gen == mg)
                    .map(|h| Arc::clone(&h.policy))
            }) {
                return Ok(hit);
            }
        }
        let cq: Vec<Quad> = snap.quads_in_graph(&cn, None, None, None).collect();
        let mq: Vec<Quad> = snap.quads_in_graph(&mn, None, None, None).collect();
        let policy = Arc::new(compile_marking_policy(&cq, &mq, &[])?);
        if let (Some(cg), Some(mg)) = (cg_opt, mg_opt) {
            if let Ok(mut c) = self.policy_cache.write() {
                c.insert(
                    key,
                    CachedPolicy {
                        ctrl_gen: cg,
                        mk_gen: mg,
                        policy: Arc::clone(&policy),
                    },
                );
            }
        }
        Ok(policy)
    }

    fn collect_reifier_edges(snap: &dyn Graph) -> Vec<(Option<String>, Quad)> {
        let rp = NamedNode::new(LO_RDF_REIFIES_FILTER);
        let mut out: Vec<_> = snap
            .quads(None, Some(&rp), None)
            .map(|q| (None, q))
            .collect();
        for ng in snap
            .named_graphs()
            .filter(|g| !g.0.starts_with("urn:rena:lo:"))
        {
            out.extend(
                snap.quads_in_graph(&ng, None, Some(&rp), None)
                    .map(|q| (Some(ng.0.clone()), q)),
            );
        }
        out
    }

    fn filter_from_policy(
        policy: Arc<CompiledMarkingPolicyData>,
        snap: &dyn Graph,
        pm: &PrincipalMarkings,
        extra: Option<&dyn Graph>,
    ) -> Arc<CompiledLoSnapshotFilter> {
        let need_edges = policy.has_fine_grained_rules() || !policy.reifier_reqs.is_empty();
        let mut edges = if need_edges {
            Self::collect_reifier_edges(snap)
        } else {
            Vec::new()
        };
        if let (true, Some(eg)) = (need_edges, extra) {
            edges.extend(Self::collect_reifier_edges(eg));
        }
        let is_admin = pm.tier == RlsPrincipalTier::SystemAdmin;
        Arc::new(CompiledLoSnapshotFilter::new(
            policy,
            is_admin,
            &pm.allow_markings,
            &pm.deny_markings,
            &edges,
        ))
    }

    pub fn build_filter(
        &self,
        snap: &dyn Graph,
        inc: usize,
        ds: &str,
        pm: &PrincipalMarkings,
    ) -> LoResult<Arc<CompiledLoSnapshotFilter>> {
        let policy = self.compile_policy_for_graph(snap, inc, ds)?;
        Ok(Self::filter_from_policy(policy, snap, pm, None))
    }

    pub fn build_filter_for_dataset<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        pm: &PrincipalMarkings,
    ) -> LoResult<Option<Arc<CompiledLoSnapshotFilter>>> {
        let snap = ds.default_graph().map_err(storage_err)?;
        let policy = self.compile_policy_for_graph(&snap, inc, name)?;
        if !policy.is_active() && pm.deny_markings.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::filter_from_policy(policy, &snap, pm, None)))
    }

    pub fn is_branch_visible<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        branch: &str,
        pm: &PrincipalMarkings,
    ) -> LoResult<bool> {
        Ok(self
            .build_filter_for_dataset(ds, inc, name, pm)?
            .is_none_or(|f| f.is_branch_visible(branch)))
    }

    pub fn wrap_lo_view<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        base: Arc<dyn LoSnapshotView>,
        pm: &PrincipalMarkings,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        Ok(match self.build_filter_for_dataset(ds, inc, name, pm)? {
            Some(f) => Arc::new(RlsFilteredLoSnapshotView::new(base, f)),
            None => base,
        })
    }

    pub fn capture_shared_canonical_view<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        cursor: u64,
        pm: Option<&PrincipalMarkings>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        let g = ds.default_graph().map_err(storage_err)?;
        let txid_opt = g
            .snapshot_txid()
            .or_else(|| ds.committed_version())
            .filter(|&v| v > 0);
        let filter_opt = match pm {
            Some(p) => self.build_filter_for_dataset(ds, inc, name, p)?,
            None => None,
        };
        let key = (inc, name.to_string(), vis_class_hash(filter_opt.as_deref()));
        let hit = txid_opt.and_then(|txid| {
            self.base_snap_cache
                .read()
                .ok()?
                .get(&key)
                .filter(|e| e.state_gen == txid && e.snap.cursor() == cursor)
                .map(|e| Arc::clone(&e.snap))
        });
        let base_arc = match hit {
            Some(c) => c,
            None => {
                let cap = Arc::new(match filter_opt.as_deref() {
                    Some(f) if f.policy().marking_policy_enabled => {
                        CanonicalSnapshotView::capture_filtered(
                            ds,
                            name,
                            inc,
                            cursor,
                            None,
                            None,
                            Some(&|gi| f.is_graph_visible_raw(gi)),
                        )?
                    }
                    _ => CanonicalSnapshotView::capture(ds, name, inc, cursor, None, None)?,
                });
                if let (Some(txid), Ok(mut m)) = (txid_opt, self.base_snap_cache.write()) {
                    m.insert(
                        key,
                        CachedBaseSnap {
                            state_gen: txid,
                            snap: Arc::clone(&cap),
                        },
                    );
                }
                cap
            }
        };
        Ok(match filter_opt {
            Some(f) => Arc::new(RlsFilteredLoSnapshotView::new(base_arc, f)),
            None => base_arc,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_ref_sparql_query<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        target: &LoRef,
        merged_view: Option<&dyn LoSnapshotView>,
        sparql: &str,
        pm: &PrincipalMarkings,
    ) -> LoResult<Value> {
        is_branch_err_404(self, ds, inc, name, target, pm)?;
        let bad_q =
            |e: String| lo_bad_req("/query", "invalid_sparql_query", e, "valid SPARQL query");
        let parsed = parse_query_with_version(sparql, SparqlVersionProfile::V1_2)
            .map_err(|e| bad_q(e.to_string()))?;
        let alg = algebra::translate(&parsed).map_err(|e| bad_q(e.to_string()))?;
        let (cfg, g) = (
            ExecConfig::default(),
            ds.default_graph().map_err(storage_err)?,
        );
        let res = if matches!(target, LoRef::Canonical { .. }) && merged_view.is_none() {
            let filter = Arc::new(EngineFilterAdapter(self.build_filter(&g, inc, name, pm)?));
            execute_query_with_config(&RlsFilteredDataset { inner: ds, filter }, &alg, &cfg)
        } else {
            let tmp = MemoryDataset::new(ds.tenant());
            if let Some(view) = merged_view {
                let mut tx = tmp.begin_write().map_err(storage_err)?;
                view.visit_merged_quads(None, None, None, false, &mut |q| {
                    let _ = tx.insert(q);
                    true
                });
                tx.commit().map_err(storage_err)?;
            }
            let policy = self.compile_policy_for_graph(&g, inc, name)?;
            let tg = tmp.default_graph().ok();
            let filter = Arc::new(EngineFilterAdapter(Self::filter_from_policy(
                policy,
                &g,
                pm,
                tg.as_ref().map(|x| x as &dyn Graph),
            )));
            execute_query_with_config(
                &RlsFilteredDataset {
                    inner: &tmp,
                    filter,
                },
                &alg,
                &cfg,
            )
        }
        .map_err(|e| LoError::Internal(format!("SPARQL execution error: {e}")))?;
        match (res, &alg.form) {
            (QueryResult::Select(rows), QueryForm::Select { .. }) => Ok(to_select_json(
                &parsed.select_projection_vars().unwrap_or_default(),
                &rows,
            )),
            (QueryResult::Ask(b), QueryForm::Ask) => Ok(to_ask_json(b)),
            (QueryResult::Construct(quads), _) => Ok(
                json!({ "quad_count": quads.len(), "quads": quads.iter().map(|q| format!("{q:?}")).collect::<Vec<_>>() }),
            ),
            other => Err(LoError::Internal(format!(
                "unexpected SPARQL result: {:?}",
                other.1
            ))),
        }
    }

    pub fn get_markings_policy<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
    ) -> LoResult<MarkingsPolicyResponseDto> {
        let g = ds.default_graph().map_err(storage_err)?;
        Ok(extract_marking_policy_dto(
            name,
            self.compile_policy_for_graph(&g, inc, name)?.as_ref(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put_markings_policy<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        req: &MarkingsPutRequestDto,
        cas: &CasTarget,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<MarkingsPolicyResponseDto> {
        validate_marking_rules(req.default_required_marking.as_deref(), &req.rules)?;
        self.write_markings_inner(
            ds,
            inc,
            name,
            req.expected_generation,
            cas,
            false,
            cancel,
            |cur| {
                Ok((
                    req.marking_policy_enabled,
                    req.default_required_marking.clone(),
                    req.rules.clone(),
                    cur.markings_generation,
                ))
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn patch_markings_policy<D: Dataset>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        req: &MarkingsPatchRequestDto,
        cas: &CasTarget,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<MarkingsPolicyResponseDto> {
        self.write_markings_inner(
            ds,
            inc,
            name,
            req.expected_generation,
            cas,
            true,
            cancel,
            |cur| apply_markings_patch(cur, req),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_markings_inner<D: Dataset, F: FnOnce(&CompiledMarkingPolicyData) -> PolicyResult>(
        &self,
        ds: &D,
        inc: usize,
        name: &str,
        body_exp: Option<u64>,
        cas: &CasTarget,
        req_pre: bool,
        cancel: Option<&AtomicBool>,
        f: F,
    ) -> LoResult<MarkingsPolicyResponseDto> {
        let exp = check_markings_precondition(body_exp, cas, req_pre)?;
        let gate = self.gate(inc, name);
        let _g = gate.acquire_wait(Duration::from_secs(10), cancel)?;
        let mut tx = ds
            .begin_write_wait(Duration::from_secs(10))
            .map_err(storage_err)?;
        let live = ds.default_graph().map_err(storage_err)?;
        let cur = self.compile_policy_for_graph(&live, inc, name)?;
        check_markings_gen_match(exp, cur.markings_generation)?;
        let (enabled, default_req, rules, cur_gen) = f(&cur)?;
        let (mk, ctrl, subj) = (
            NamedNode::new(LO_MARKINGS_GRAPH),
            NamedNode::new(LO_CONTROL_GRAPH),
            Term::NamedNode(NamedNode::new(CONTROL_SUBJECT)),
        );
        for old in live.quads_in_graph(&mk, None, None, None) {
            tx.remove(&Quad {
                g: Some(mk.clone()),
                ..old
            })
            .map_err(storage_err)?;
        }
        for q in markings_rules_to_quads(&rules)? {
            tx.insert(&q).map_err(storage_err)?;
        }
        for (pi, vo) in
            markings_control_entries(enabled, default_req.as_deref(), cur_gen.saturating_add(1))
        {
            let p = NamedNode::new(pi);
            for old in live.quads_in_graph(&ctrl, Some(&subj), Some(&p), None) {
                tx.remove(&Quad {
                    g: Some(ctrl.clone()),
                    ..old
                })
                .map_err(storage_err)?;
            }
            if let Some(v) = vo {
                tx_insert_quad(&mut *tx, &ctrl, &subj, &p, v)?;
            }
        }
        tx.commit().map_err(storage_err)?;
        if let Ok(mut c) = self.policy_cache.write() {
            c.remove(&(inc, name.to_string()));
        }
        if let Ok(mut c) = self.base_snap_cache.write() {
            c.retain(|(i, n, _), _| !(*i == inc && n == name));
        }
        self.get_markings_policy(ds, inc, name)
    }
}

impl RowSecurityFilterPort for RowSecurityEngine {
    fn is_marking_policy_active(
        &self,
        snap: &dyn Graph,
        inc: usize,
        ds: &str,
    ) -> Result<bool, StorageError> {
        self.compile_policy_for_graph(snap, inc, ds)
            .map(|p| p.is_active())
            .map_err(|e| StorageError::Corruption(e.to_string()))
    }

    fn plan_read_for_graph(
        &self,
        snap: &dyn Graph,
        inc: usize,
        ds: &str,
        pm: &PrincipalMarkings,
    ) -> Result<RlsReadPlan, StorageError> {
        let policy = self
            .compile_policy_for_graph(snap, inc, ds)
            .map_err(|e| StorageError::Corruption(e.to_string()))?;
        if !policy.is_active()
            && pm.deny_markings.is_empty()
            && (pm.tier == RlsPrincipalTier::SystemAdmin
                || !snap
                    .named_graphs()
                    .any(|ng| ng.0.starts_with("urn:rena:lo:")))
        {
            return Ok(RlsReadPlan::UnrestrictedPassThrough);
        }
        let filter = self
            .build_filter(snap, inc, ds, pm)
            .map_err(|e| StorageError::Corruption(e.to_string()))?;
        Ok(RlsReadPlan::Enforced(Arc::new(EngineFilterAdapter(filter))))
    }
}

pub fn is_branch_err_404<D: Dataset>(
    rls: &RowSecurityEngine,
    ds: &D,
    inc: usize,
    name: &str,
    target: &LoRef,
    pm: &PrincipalMarkings,
) -> LoResult<()> {
    if let LoRef::Branch { name: b, .. } = target {
        if !rls.is_branch_visible(ds, inc, name, b, pm)? {
            return Err(LoError::NotFound(format!("branch '{b}' not found")));
        }
    }
    Ok(())
}
