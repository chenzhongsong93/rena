//! Living Ontology v2 `OP3` 作用域化增量 SHACL 校验（Carbon A9-1 + B1）与领域中立重分类提示生成。

use crate::schema_epoch::CompiledEpochEntry;
use crate::sparql_bridge::LoSparqlBridge;
use rena_lo_ops::{
    build_perspectival_reclassify_hint, collect_reifier_index, is_vocab_or_meta_pred,
    lo_parse_uint, lo_term_key, LO_RDF_REIFIES,
};
use rena_lo_spi::{
    AblationSpec, JsonTerm, LoError, LoResult, LoSnapshotView, PerspectivalReclassifyHintDto,
    ScopedShaclViolationDto, RMETA_CURSOR,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_shacl::engine::CoreValidator;
use rena_shacl::shape::property_shape::{path_canonical, PathExpr};
use rena_storage::Graph;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

#[derive(Default)]
pub struct ScopedOp3Output {
    pub violations: Vec<ScopedShaclViolationDto>,
    pub reclassify_hints: Vec<PerspectivalReclassifyHintDto>,
    pub unscoped_naked_triples_skipped: usize,
}

/// Carbon A9-1 + B1：`validFrom > 0` 仅校验含 `rmeta:cursor >= validFrom`、`delta_adds` 或新增 SRL 派生焦点；
/// 绝不按 `graph_generation` 反溯污染 Mode U 历史裸三元组，并准确计入 `unscoped_naked_triples_skipped`。
pub fn run_scoped_op3_validation(
    bridge: Arc<LoSparqlBridge>,
    epoch_entry: Option<&CompiledEpochEntry>,
    snap: &dyn LoSnapshotView,
    ablation: &AblationSpec,
) -> LoResult<ScopedOp3Output> {
    let base_quads = crate::collect_merged_quads(snap, false);
    run_scoped_op3_validation_with_derived(
        bridge,
        epoch_entry,
        &base_quads,
        &[],
        snap,
        ablation,
        true,
    )
}

/// 在 `base_quads ∪ derived_quads`（去重后的推理闭包稳定视图）上执行作用域化 SHACL 校验（`BUG-LO-03`）。
pub fn run_scoped_op3_validation_with_derived(
    bridge: Arc<LoSparqlBridge>,
    epoch_entry: Option<&CompiledEpochEntry>,
    base_quads: &[Quad],
    derived_quads: &[Quad],
    snap: &dyn LoSnapshotView,
    ablation: &AblationSpec,
    include_reclassify_hints: bool,
) -> LoResult<ScopedOp3Output> {
    let Some((entry, shapes)) = epoch_entry.and_then(|e| e.user_shapes.as_ref().map(|s| (e, s)))
    else {
        return Ok(ScopedOp3Output {
            violations: Vec::new(),
            reclassify_hints: Vec::new(),
            unscoped_naked_triples_skipped: 0,
        });
    };
    let index = &entry.ontology_index;

    let cursor = snap.cursor();
    let mut always_shapes: BTreeSet<Term> = BTreeSet::new();
    let mut windowed: BTreeMap<u64, BTreeSet<Term>> = BTreeMap::new();
    for (sid, &(vf, vu, _)) in &index.shape_windows {
        if vf > cursor || vu.is_some_and(|u| cursor >= u) {
            continue;
        }
        if vf == 0 || ablation.disable_shacl_scope_window {
            always_shapes.insert(sid.clone());
        } else {
            windowed.entry(vf).or_default().insert(sid.clone());
        }
    }
    if always_shapes.is_empty() && windowed.is_empty() {
        return Ok(ScopedOp3Output {
            violations: Vec::new(),
            reclassify_hints: Vec::new(),
            unscoped_naked_triples_skipped: 0,
        });
    }

    let mut merged_refs: Vec<&Quad> = Vec::with_capacity(base_quads.len() + derived_quads.len());
    let mut seen_triples: HashSet<(&Term, &NamedNode, &Term)> =
        HashSet::with_capacity(base_quads.len() + derived_quads.len());
    for q in base_quads {
        if seen_triples.insert((&q.s, &q.p, &q.o)) {
            merged_refs.push(q);
        }
    }
    let mut delta_adds: Vec<Quad> = Vec::new();
    snap.visit_delta_adds(&mut |q| {
        delta_adds.push(q.clone());
        true
    });
    let mut delta_focus: BTreeMap<String, Term> = BTreeMap::new();
    let mut push_focus = |q: &Quad| {
        delta_focus
            .entry(lo_term_key(&q.s))
            .or_insert_with(|| q.s.clone());
        if matches!(&q.o, Term::NamedNode(_) | Term::BlankNode(_)) {
            delta_focus
                .entry(lo_term_key(&q.o))
                .or_insert_with(|| q.o.clone());
        }
        if q.p.0 == LO_RDF_REIFIES {
            if let Term::Triple(tt) = &q.o {
                delta_focus
                    .entry(lo_term_key(tt.s()))
                    .or_insert_with(|| tt.s().clone());
            }
        }
    };
    let mut delta_set: HashSet<(&Term, &NamedNode, &Term)> =
        HashSet::with_capacity(delta_adds.len());
    for q in &delta_adds {
        delta_set.insert((&q.s, &q.p, &q.o));
        push_focus(q);
    }
    for q in derived_quads {
        if seen_triples.insert((&q.s, &q.p, &q.o)) {
            push_focus(q);
            merged_refs.push(q);
        }
    }
    drop(seen_triples);

    let mut reified_cursors: HashMap<(&Term, &NamedNode, &Term), u64> = HashMap::new();
    let mut unscoped_skipped = 0usize;
    if !windowed.is_empty() {
        let mut subj_cursors: HashMap<&Term, u64> = HashMap::new();
        let mut reifies_pairs: Vec<(&Term, &TripleTerm)> = Vec::new();
        for &q in &merged_refs {
            if q.p.0 == RMETA_CURSOR {
                if let Some(c) = lo_parse_uint(&q.o) {
                    subj_cursors
                        .entry(&q.s)
                        .and_modify(|e| *e = (*e).max(c))
                        .or_insert(c);
                }
            } else if q.p.0 == LO_RDF_REIFIES {
                if let Term::Triple(tt) = &q.o {
                    reifies_pairs.push((&q.s, tt.as_ref()));
                }
            }
        }
        reified_cursors.reserve(reifies_pairs.len());
        let mut reified_preds: HashSet<&str> = HashSet::new();
        for (r_subj, tt) in reifies_pairs {
            if let Some(&c) = subj_cursors.get(r_subj) {
                reified_preds.insert(tt.p.0.as_str());
                reified_cursors
                    .entry((tt.s(), &tt.p, tt.o()))
                    .and_modify(|e| *e = (*e).max(c))
                    .or_insert(c);
            }
        }
        let has_delta = !delta_set.is_empty();
        for q in base_quads {
            if is_vocab_or_meta_pred(&q.p.0) {
                continue;
            }
            let tk = (&q.s, &q.p, &q.o);
            let in_reif =
                reified_preds.contains(q.p.0.as_str()) && reified_cursors.contains_key(&tk);
            if !(in_reif || has_delta && delta_set.contains(&tk)) {
                unscoped_skipped += 1;
            }
        }
    }

    let slice_snap = IndexedSliceSnapshot::build(&merged_refs, !windowed.is_empty());
    let validator = CoreValidator::with_sparql_evaluator(bridge);
    let (mut violations, mut reclassify_hints) = (Vec::new(), Vec::new());
    type ReclassifyCtx = (
        Vec<Quad>,
        BTreeMap<(String, String, String), u64>,
        BTreeMap<(String, String, String), BTreeSet<String>>,
    );
    let mut reclassify_ctx: Option<ReclassifyCtx> = None;

    let mut run_batch = |sids: &BTreeSet<Term>, focus: Option<&[Term]>| -> LoResult<()> {
        if sids.is_empty() || focus.is_some_and(<[Term]>::is_empty) {
            return Ok(());
        }
        let report = match focus {
            Some(f) => validator.validate_focus_nodes(&slice_snap, shapes, sids, f),
            None => validator.validate_active_shapes(&slice_snap, shapes, sids),
        }
        .map_err(|e| LoError::Internal(format!("OP3 validation error: {e}")))?;
        for r in report.results {
            let skey = lo_term_key(&r.source_shape);
            let clean_shape = skey.strip_prefix("iri:").unwrap_or(&skey).to_string();
            let path_str = r.result_path.as_ref().map(path_canonical);
            let path_iri = match r.result_path.as_ref() {
                Some(PathExpr::Predicate(n)) => Some(n.0.clone()),
                _ => index
                    .shape_windows
                    .get(&r.source_shape)
                    .and_then(|(_, _, p)| p.clone()),
            };
            let parent_persp = index
                .prop_to_parent_shapes
                .get(&skey)
                .is_some_and(|ps| ps.iter().any(|p| index.perspectival_targets.contains(p)));
            let persp = index.perspectival_targets.contains(&clean_shape)
                || path_iri
                    .as_deref()
                    .is_some_and(|p| index.perspectival_targets.contains(p))
                || parent_persp;
            let msg = r
                .messages
                .first()
                .map(|m| m.lexical.clone())
                .unwrap_or_else(|| "SHACL violation".into());
            violations.push(ScopedShaclViolationDto {
                shape_iri: clean_shape.clone(),
                focus_node: JsonTerm::from_rdf_term(&r.focus_node),
                path: path_str,
                message: msg,
                severity: r.severity.0.clone(),
                perspectival: persp,
            });
            if include_reclassify_hints && persp {
                let (mq, tc, bh) = reclassify_ctx.get_or_insert_with(|| {
                    let owned: Vec<Quad> = merged_refs.iter().map(|q| (*q).clone()).collect();
                    let (tc, bh) = collect_reifier_index(&owned);
                    (owned, tc, bh)
                });
                if let Some(opt) = build_perspectival_reclassify_hint(
                    &clean_shape,
                    &r.focus_node,
                    path_iri.as_deref(),
                    mq,
                    tc,
                    bh,
                    cursor,
                ) {
                    reclassify_hints.push(opt);
                }
            }
        }
        Ok(())
    };

    if !always_shapes.is_empty() {
        run_batch(&always_shapes, None)?;
    }
    for (vf, sids) in windowed {
        let mut eligible: HashSet<&Term> = HashSet::new();
        for t in delta_focus.values() {
            if slice_snap.has_node(t) {
                eligible.insert(t);
            }
        }
        for (&(sk, _, ok), &c) in &reified_cursors {
            if c >= vf && c <= cursor {
                if slice_snap.has_node(sk) {
                    eligible.insert(sk);
                }
                if matches!(ok, Term::NamedNode(_) | Term::BlankNode(_)) && slice_snap.has_node(ok)
                {
                    eligible.insert(ok);
                }
            }
        }
        let fvec: Vec<Term> = eligible.into_iter().cloned().collect();
        run_batch(&sids, Some(&fvec))?;
    }

    Ok(ScopedOp3Output {
        violations,
        reclassify_hints,
        unscoped_naked_triples_skipped: unscoped_skipped,
    })
}

struct IndexedSliceSnapshot<'a> {
    quads: Vec<&'a Quad>,
    by_subj: HashMap<&'a Term, Vec<usize>>,
    by_pred: HashMap<&'a NamedNode, Vec<usize>>,
    obj_nodes: HashSet<&'a Term>,
}

impl<'a> IndexedSliceSnapshot<'a> {
    fn build(quads: &[&'a Quad], need_obj_nodes: bool) -> Self {
        let cap = (quads.len() / 2).max(16);
        let mut by_subj: HashMap<&'a Term, Vec<usize>> = HashMap::with_capacity(cap);
        let mut by_pred: HashMap<&'a NamedNode, Vec<usize>> = HashMap::with_capacity(64);
        let mut obj_nodes: HashSet<&'a Term> = if need_obj_nodes {
            HashSet::with_capacity(cap)
        } else {
            HashSet::new()
        };
        for (idx, &q) in quads.iter().enumerate() {
            by_subj.entry(&q.s).or_default().push(idx);
            by_pred.entry(&q.p).or_default().push(idx);
            if need_obj_nodes && matches!(&q.o, Term::NamedNode(_) | Term::BlankNode(_)) {
                obj_nodes.insert(&q.o);
            }
        }
        Self {
            quads: quads.to_vec(),
            by_subj,
            by_pred,
            obj_nodes,
        }
    }

    fn has_node(&self, t: &Term) -> bool {
        self.by_subj.contains_key(t) || self.obj_nodes.contains(t)
    }
}

impl Graph for IndexedSliceSnapshot<'_> {
    fn quads<'a>(
        &'a self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + 'a> {
        let (pc, oc) = (p.cloned(), o.cloned());
        if let Some(sv) = s {
            let Some(idxs) = self.by_subj.get(sv) else {
                return Box::new(std::iter::empty());
            };
            return Box::new(idxs.iter().filter_map(move |&i| {
                let q = self.quads[i];
                (pc.as_ref().is_none_or(|x| &q.p == x) && oc.as_ref().is_none_or(|x| &q.o == x))
                    .then(|| q.clone())
            }));
        }
        if let Some(pv) = p {
            let Some(idxs) = self.by_pred.get(pv) else {
                return Box::new(std::iter::empty());
            };
            return Box::new(idxs.iter().filter_map(move |&i| {
                let q = self.quads[i];
                oc.as_ref().is_none_or(|x| &q.o == x).then(|| q.clone())
            }));
        }
        Box::new(
            self.quads
                .iter()
                .copied()
                .filter(move |q| oc.as_ref().is_none_or(|x| &q.o == x))
                .cloned(),
        )
    }
    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        Box::new(std::iter::empty())
    }
    fn len(&self) -> usize {
        self.quads.len()
    }
}
