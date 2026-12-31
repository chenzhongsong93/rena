//! Living Ontology v2 `OP2 RuleEvalOp`：游标窗口过滤、A7 扇出熔断、SRL 推演与结构化 ProofPath（`T-03, T-04, T-18, T-20`）。
//!
//! 架构约束：
//! - 严禁任何业务词硬编码；仅基于 `MetaBindings.signal_dimensions / salience_map / validity_windows`；
//! - 输出全结构化 JSON `SrlProofNodeDto`（含拆解后的 `JsonTripleTerm`），零在线 TriG 解析税；
//! - 严格按顶层 `rmeta:signal` 子维度分面聚合，绝不输出黑箱总分；
//! - 落实 Carbon 护栏 A7：当 `OP1` 命中 `exposure_fanout_capped` 时，暂停依赖曝光/认知拓扑的 `NOT` 规则并诚实标记 `not_rules_suspended_by_fanout_cap = true`，避免截断引发假危机告警。

use crate::schema_epoch::CompiledEpochEntry;
use crate::sparql_bridge::LoSparqlBridge;
use crate::{check_cancel, collect_json_term_iris};
use rena_lo_ops::{facet_allowed, format_json_triple_key, is_rule_valid_at_cursor, LO_RDF_TYPE};
pub use rena_lo_ops::{
    FilterGuardDto, NegativeGuardDto, Op2Truncations, SignalFacetDto, SignalItemDto,
    SrlProofNodeDto,
};
use rena_lo_spi::{
    AblationSpec, ExposureFanoutCapEntry, JsonTerm, JsonTripleTerm, LoError, LoResult,
    MetaBindings, LO_VIRTUAL_CLOCK_IRI, RMETA_BELIEF, RMETA_CURSOR, RMETA_HOLDER,
    RMETA_TRUTH_VALUE,
};
use rena_owl::engine::MaterializeLimits;
use rena_owl::srl::ast::{
    AnnPat, BodyBasicElt, BodyElt, GNode, GroupElt, Path, Pred, PredObjects, SrlBlock, SrlRule,
    SrlRuleSet, TriplePat, Verb,
};
use rena_owl::srl::{
    build_proof_path, eval_ruleset_with_proofs, stratify_ruleset, SrlGraph, SrlNegativeGuard,
    SrlProofLimits, SrlProofNode, SrlTriple,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::AtomicBool;

const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const XSD_NON_NEG_INT: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";
const DEFAULT_MAX_DERIVED_TRIPLES: u64 = 16_384;
const DEFAULT_MAX_ROUNDS: u32 = 64;
const DEFAULT_MAX_PROOF_STEPS: usize = 4_096;
const DEFAULT_MAX_PROOF_DEPTH: usize = 16;

/// `OP2` 执行输入参数
#[derive(Debug, Clone)]
pub struct Op2EvalInput<'a> {
    pub base_quads: &'a [Quad],
    pub epoch_entry: &'a CompiledEpochEntry,
    pub cursor: u64,
    pub ablation: &'a AblationSpec,
    pub facets_include: &'a BTreeSet<String>,
    pub facets_exclude: &'a BTreeSet<String>,
    pub rank_by: Option<&'a str>,
    pub max_signals: usize,
    pub fanout_capped: &'a [ExposureFanoutCapEntry],
    pub cancel: Option<&'a AtomicBool>,
}

/// `OP2` 完整执行产出（完整语义集合与统计在任何展示预算裁剪之前定格）
#[derive(Debug, Clone, Default)]
pub struct Op2EvalOutput {
    pub signal_facets: Vec<SignalFacetDto>,
    pub touched_entities: BTreeSet<String>,
    pub active_rules_count: usize,
    pub derived_total: usize,
    pub derived_quads: Vec<Quad>,
    pub full_signal_keys: BTreeSet<(String, String)>,
    pub full_signal_predicates: BTreeSet<String>,
    pub full_facet_totals: BTreeMap<String, f64>,
    pub truncations: Op2Truncations,
}

/// 执行 `OP2 RuleEvalOp`（游标窗口过滤 -> A7 扇出 `NOT` 熔断 -> 分层求值 -> ProofPath JSON 化 -> 分面聚合）
pub fn eval_lo_rules(bridge: &LoSparqlBridge, input: &Op2EvalInput<'_>) -> LoResult<Op2EvalOutput> {
    check_cancel(input.cancel)?;
    if input.ablation.disable_srl_rules {
        return Ok(Op2EvalOutput::default());
    }
    let Some(full_rs) = input.epoch_entry.ruleset.as_ref() else {
        return Ok(Op2EvalOutput::default());
    };

    let bindings = &input.epoch_entry.snapshot.bindings;
    let fanout_hit = !input.fanout_capped.is_empty();
    let mut filtered_blocks = Vec::with_capacity(full_rs.blocks.len());
    let mut active_rules_count = 0usize;
    let mut truncations = Op2Truncations::default();

    let mut rule_idx = 0usize;
    for blk in &full_rs.blocks {
        match blk {
            SrlBlock::Data(d) => filtered_blocks.push(SrlBlock::Data(d.clone())),
            SrlBlock::Rule(rule) => {
                let rule_iri = input
                    .epoch_entry
                    .rule_iris
                    .get(rule_idx)
                    .cloned()
                    .or_else(|| rule.id.clone())
                    .unwrap_or_else(|| format!("rule#{rule_idx}"));
                rule_idx += 1;

                // 1. 游标时间窗过滤：validFrom <= cursor < validUntil
                if !is_rule_valid_at_cursor(bindings, &rule_iri, input.cursor) {
                    continue;
                }

                // 2. Carbon 护栏 A7：命中 exposure maxFanout 截断时，暂停依赖曝光/认知的 NOT 规则
                if fanout_hit && rule_has_exposure_dependent_not(rule, bindings) {
                    truncations.not_rules_suspended_by_fanout_cap = true;
                    truncations.suspended_rule_iris.push(rule_iri);
                    continue;
                }

                filtered_blocks.push(SrlBlock::Rule(rule.clone()));
                active_rules_count += 1;
            }
        }
    }

    if active_rules_count == 0 {
        return Ok(Op2EvalOutput {
            active_rules_count: 0,
            truncations,
            ..Default::default()
        });
    }

    check_cancel(input.cancel)?;

    let active_rs = SrlRuleSet {
        base: full_rs.base.clone(),
        prefixes: full_rs.prefixes.clone(),
        version: full_rs.version.clone(),
        imports: Vec::new(),
        blocks: filtered_blocks,
    };
    let active_strata = stratify_ruleset(&active_rs)
        .map_err(|e| LoError::SrlRulesetError(format!("active SRL stratification failed: {e}")))?;

    let pred_filter = collect_active_rule_predicates(&active_rs);
    let inject_clock = pred_filter
        .as_ref()
        .is_none_or(|preds| preds.contains(RMETA_CURSOR));
    let clock_triple = inject_clock.then(|| {
        (
            Term::NamedNode(NamedNode::new(LO_VIRTUAL_CLOCK_IRI)),
            NamedNode::new(RMETA_CURSOR),
            Term::Literal(Literal {
                lexical: input.cursor.to_string(),
                datatype: Some(NamedNode::new(XSD_NON_NEG_INT)),
                lang: None,
                dir: None,
            }),
        )
    });
    let not_spoofed_clock =
        |q: &&Quad| !matches!(&q.s, Term::NamedNode(n) if n.0 == LO_VIRTUAL_CLOCK_IRI);
    let base_graph = match pred_filter.as_ref() {
        Some(preds) => SrlGraph::from_triples(
            input
                .base_quads
                .iter()
                .filter(not_spoofed_clock)
                .filter(|q| preds.contains(q.p.0.as_str()))
                .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
                .chain(clock_triple),
        ),
        None => SrlGraph::from_triples(
            input
                .base_quads
                .iter()
                .filter(not_spoofed_clock)
                .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
                .chain(clock_triple),
        ),
    };
    let limits = MaterializeLimits {
        max_derived_triples: (base_graph.len() as u64).saturating_add(DEFAULT_MAX_DERIVED_TRIPLES),
        max_rounds: DEFAULT_MAX_ROUNDS,
        max_derivation_records: DEFAULT_MAX_DERIVED_TRIPLES,
    };
    let proof_limits = SrlProofLimits {
        max_proof_steps: DEFAULT_MAX_PROOF_STEPS,
        max_proof_depth: DEFAULT_MAX_PROOF_DEPTH,
    };

    let eval_res = eval_ruleset_with_proofs(
        &active_rs,
        &active_strata,
        &base_graph,
        bridge,
        &limits,
        &proof_limits,
    )
    .map_err(|e| LoError::SrlRulesetError(format!("SRL evaluation failed: {e}")))?;

    truncations.proof_truncated = eval_res.proof_truncated;
    truncations.srl_compute_capped = eval_res.derived.len() as u64 >= DEFAULT_MAX_DERIVED_TRIPLES
        || eval_res.stats.rounds >= DEFAULT_MAX_ROUNDS;

    let derived_quads: Vec<Quad> = eval_res
        .derived
        .iter()
        .map(|t| Quad::triple(t.0.clone(), t.1.clone(), t.2.clone()))
        .collect();

    // 3. 过滤信号谓词、按完整未截断闭包统计语义指标，再延迟构造展示条目的 ProofPath
    struct PendingSignal<'a> {
        pred_iri: &'a str,
        top_dim: String,
        triple: &'a SrlTriple,
        jt: JsonTripleTerm,
        salience: f64,
    }
    let mut pending: Vec<PendingSignal<'_>> = Vec::new();
    for triple in eval_res.derived.iter() {
        check_cancel(input.cancel)?;
        let pred_iri = triple.1 .0.as_str();
        let Some(ancestors) = bindings.signal_dimensions.get(pred_iri) else {
            continue;
        };
        let top_dim = ancestors
            .last()
            .map(String::as_str)
            .unwrap_or(pred_iri)
            .to_string();
        if !facet_allowed(
            pred_iri,
            &top_dim,
            input.facets_include,
            input.facets_exclude,
            &input.ablation.excluded_signal_facets,
        ) {
            continue;
        }
        let salience = if input.ablation.disable_salience_weighting {
            1.0
        } else {
            bindings
                .salience_map
                .get(pred_iri)
                .or_else(|| bindings.salience_map.get(&top_dim))
                .copied()
                .unwrap_or(1.0)
        };
        if salience <= 0.0 && !input.ablation.disable_salience_weighting {
            continue;
        }
        pending.push(PendingSignal {
            pred_iri,
            top_dim,
            triple,
            jt: srl_triple_to_json(triple),
            salience,
        });
    }
    pending.sort_by(|a, b| {
        b.salience
            .total_cmp(&a.salience)
            .then_with(|| a.jt.cmp(&b.jt))
    });

    // 先在未截断完整授权信号闭包上定格触点集合、全量信号键、全量谓词集与分面总和（BUG-LO-04）
    let mut touched_entities = BTreeSet::new();
    let mut full_signal_keys = BTreeSet::new();
    let mut full_signal_predicates = BTreeSet::new();
    let mut full_facet_totals: BTreeMap<String, f64> = BTreeMap::new();
    for sig in &pending {
        collect_json_term_iris(&sig.jt.s, &mut touched_entities);
        collect_json_term_iris(&sig.jt.o, &mut touched_entities);
        full_signal_keys.insert((sig.pred_iri.to_string(), format_json_triple_key(&sig.jt)));
        full_signal_predicates.insert(sig.pred_iri.to_string());
        *full_facet_totals.entry(sig.top_dim.clone()).or_insert(0.0) += sig.salience;
    }

    // 仅在最终展示出口按 budget.max_signals 裁剪并构造 ProofPath，各维度 salience_sum 保持未截断真实和
    if input.max_signals > 0 && pending.len() > input.max_signals {
        pending.truncate(input.max_signals);
        truncations.signals_capped = true;
    }
    let mut by_dim: BTreeMap<String, Vec<SignalItemDto>> = BTreeMap::new();
    for sig in pending {
        let proof_node = build_proof_path(
            sig.triple,
            &base_graph,
            &eval_res.derivations,
            proof_limits.max_proof_depth,
        );
        let rule_id = eval_res
            .derivations
            .get(sig.triple)
            .and_then(|d| d.rule_id.clone());
        by_dim
            .entry(sig.top_dim.clone())
            .or_default()
            .push(SignalItemDto {
                signal_predicate: sig.pred_iri.to_string(),
                top_dimension: sig.top_dim,
                triple: sig.jt,
                salience: sig.salience,
                rule_id,
                proof_path: proof_node_to_dto(&proof_node),
            });
    }

    let mut signal_facets: Vec<SignalFacetDto> = full_facet_totals
        .iter()
        .map(|(dimension, &salience_sum)| SignalFacetDto {
            dimension: dimension.clone(),
            salience_sum,
            signals: by_dim.remove(dimension).unwrap_or_default(),
        })
        .collect();

    // 仅在显式指定 rank_by 时将目标维度置顶，否则按维度 IRI 确定性排序（无黑箱总分）
    if let Some(preferred_dim) = input.rank_by {
        signal_facets.sort_by(|a, b| {
            let a_pref = a.dimension == preferred_dim;
            let b_pref = b.dimension == preferred_dim;
            b_pref
                .cmp(&a_pref)
                .then_with(|| a.dimension.cmp(&b.dimension))
        });
    }

    Ok(Op2EvalOutput {
        signal_facets,
        touched_entities,
        active_rules_count,
        derived_total: derived_quads.len(),
        derived_quads,
        full_signal_keys,
        full_signal_predicates,
        full_facet_totals,
        truncations,
    })
}

fn collect_active_rule_predicates(rs: &SrlRuleSet) -> Option<HashSet<&str>> {
    let mut preds = HashSet::new();
    let ok = rs.blocks.iter().all(|blk| match blk {
        SrlBlock::Data(dts) => dts
            .iter()
            .all(|d| collect_pat_parts(&d.s, &d.pred, &d.o, &d.anns, &mut preds)),
        SrlBlock::Rule(r) => {
            r.head
                .iter()
                .all(|h| collect_pat_parts(&h.s, &h.pred, &h.o, &h.anns, &mut preds))
                && r.body.iter().all(|e| match e {
                    BodyElt::Triples(tps) => tps
                        .iter()
                        .all(|t| collect_pat_parts(&t.s, &t.pred, &t.o, &t.anns, &mut preds)),
                    BodyElt::Not { body, .. } => body.iter().all(|b| match b {
                        BodyBasicElt::Triples(tps) => tps
                            .iter()
                            .all(|t| collect_pat_parts(&t.s, &t.pred, &t.o, &t.anns, &mut preds)),
                        BodyBasicElt::Filter(_) => true,
                    }),
                    BodyElt::Group { body, .. } => body.iter().all(|g| match g {
                        GroupElt::Triples(tps) => tps
                            .iter()
                            .all(|t| collect_pat_parts(&t.s, &t.pred, &t.o, &t.anns, &mut preds)),
                        _ => true,
                    }),
                    BodyElt::Filter(_) | BodyElt::Assign { .. } => true,
                })
        }
    });
    ok.then_some(preds)
}

fn collect_pat_parts<'a>(
    s: &'a GNode,
    pred: &'a Pred,
    o: &'a GNode,
    anns: &'a [AnnPat],
    preds: &mut HashSet<&'a str>,
) -> bool {
    collect_pred(pred, preds)
        && collect_gnode(s, preds)
        && collect_gnode(o, preds)
        && collect_anns(anns, preds)
}

fn collect_pred<'a>(pred: &'a Pred, preds: &mut HashSet<&'a str>) -> bool {
    match pred {
        Pred::Iri(nn) => {
            preds.insert(nn.0.as_str());
            true
        }
        Pred::A => {
            preds.insert(LO_RDF_TYPE);
            true
        }
        Pred::Path(p) => collect_path(p, preds),
        Pred::Var(_) => false,
    }
}

fn collect_path<'a>(path: &'a Path, preds: &mut HashSet<&'a str>) -> bool {
    match path {
        Path::Iri(nn) => {
            preds.insert(nn.0.as_str());
            true
        }
        Path::A => {
            preds.insert(LO_RDF_TYPE);
            true
        }
        Path::Inverse(inner) => collect_path(inner, preds),
        Path::Seq(seq) => seq.iter().all(|p| collect_path(p, preds)),
    }
}

fn collect_gnode<'a>(node: &'a GNode, preds: &mut HashSet<&'a str>) -> bool {
    let ok_verb = |v: &'a Verb, out: &mut HashSet<&'a str>| match v {
        Verb::Iri(n) => {
            out.insert(n.0.as_str());
            true
        }
        Verb::A => {
            out.insert(LO_RDF_TYPE);
            true
        }
        Verb::Var(_) => false,
    };
    match node {
        GNode::Var(_) | GNode::Iri(_) | GNode::Literal(_) | GNode::BNode(_) | GNode::Nil => true,
        GNode::Collection(_) => false,
        GNode::BNodePlist(pos) => collect_pos(pos, preds),
        GNode::TripleTerm(tt) => {
            ok_verb(&tt.p, preds) && collect_gnode(&tt.s, preds) && collect_gnode(&tt.o, preds)
        }
        GNode::Reified(r) => {
            preds.insert(RDF_REIFIES);
            ok_verb(&r.pred, preds) && collect_gnode(&r.s, preds) && collect_gnode(&r.o, preds)
        }
    }
}

fn collect_anns<'a>(anns: &'a [AnnPat], preds: &mut HashSet<&'a str>) -> bool {
    anns.iter().all(|a| {
        preds.insert(RDF_REIFIES);
        match a {
            AnnPat::Reifier(_) => true,
            AnnPat::Block(pos) => collect_pos(pos, preds),
        }
    })
}

fn collect_pos<'a>(pos: &'a [PredObjects], preds: &mut HashSet<&'a str>) -> bool {
    pos.iter().all(|po| {
        collect_pred(&po.pred, preds)
            && po
                .objects
                .iter()
                .all(|(obj, anns)| collect_gnode(obj, preds) && collect_anns(anns, preds))
    })
}

fn rule_has_exposure_dependent_not(rule: &SrlRule, bindings: &MetaBindings) -> bool {
    let mut has_not = false;
    let mut risky_not = false;
    let mut body_exp = false;
    for elt in &rule.body {
        match elt {
            BodyElt::Triples(tps) => body_exp |= tps_touch(tps, bindings, false),
            BodyElt::Group { body, .. } => {
                for g in body {
                    if let GroupElt::Triples(tps) = g {
                        body_exp |= tps_touch(tps, bindings, false);
                    }
                }
            }
            BodyElt::Not { body, .. } => {
                has_not = true;
                for b in body {
                    if let BodyBasicElt::Triples(tps) = b {
                        risky_not |= tps_touch(tps, bindings, true);
                    }
                }
            }
            _ => {}
        }
    }
    has_not && (risky_not || body_exp)
}

fn tps_touch(tps: &[TriplePat], b: &MetaBindings, var_risky: bool) -> bool {
    tps.iter().any(|tp| {
        pred_touches(&tp.pred, b, var_risky) || gnode_touches(&tp.o) || gnode_touches(&tp.s)
    })
}

fn pred_touches(pred: &Pred, b: &MetaBindings, var_risky: bool) -> bool {
    match pred {
        Pred::Iri(nn) => iri_touches(&nn.0, b),
        Pred::Var(_) => var_risky,
        Pred::A => false,
        Pred::Path(p) => path_touches(p, b),
    }
}

fn path_touches(path: &Path, b: &MetaBindings) -> bool {
    match path {
        Path::Iri(nn) => iri_touches(&nn.0, b),
        Path::A => false,
        Path::Inverse(inner) => path_touches(inner, b),
        Path::Seq(seq) => seq.iter().any(|p| path_touches(p, b)),
    }
}

fn iri_touches(iri: &str, b: &MetaBindings) -> bool {
    b.is_exposure_prop(iri)
        || matches!(
            iri,
            RMETA_BELIEF | RMETA_HOLDER | RMETA_TRUTH_VALUE | RDF_REIFIES
        )
}

fn gnode_touches(node: &GNode) -> bool {
    match node {
        GNode::Iri(nn) => nn.0 == RMETA_BELIEF,
        GNode::TripleTerm(tt) => {
            matches!(&tt.p, Verb::Iri(nn) if nn.0 == RMETA_HOLDER || nn.0 == RMETA_TRUTH_VALUE)
                || gnode_touches(&tt.s)
                || gnode_touches(&tt.o)
        }
        GNode::Reified(_) => true,
        _ => false,
    }
}

fn srl_triple_to_json(t: &SrlTriple) -> JsonTripleTerm {
    JsonTripleTerm {
        s: JsonTerm::from_rdf_term(&t.0),
        p: t.1 .0.clone(),
        o: JsonTerm::from_rdf_term(&t.2),
    }
}

fn proof_node_to_dto(node: &SrlProofNode) -> SrlProofNodeDto {
    match node {
        SrlProofNode::Asserted { triple } => SrlProofNodeDto::Asserted {
            triple: srl_triple_to_json(triple),
        },
        SrlProofNode::DataBlock { triple } => SrlProofNodeDto::DataBlock {
            triple: srl_triple_to_json(triple),
        },
        SrlProofNode::CycleRef { triple } => SrlProofNodeDto::CycleRef {
            triple: srl_triple_to_json(triple),
        },
        SrlProofNode::DepthTruncated { triple } => SrlProofNodeDto::DepthTruncated {
            triple: srl_triple_to_json(triple),
        },
        SrlProofNode::RecordMissing { triple } => SrlProofNodeDto::RecordMissing {
            triple: srl_triple_to_json(triple),
        },
        SrlProofNode::Derived {
            triple,
            rule_id,
            stratum,
            round,
            bindings,
            premises,
            negative_guards,
            filter_guards,
            ..
        } => SrlProofNodeDto::Derived {
            triple: srl_triple_to_json(triple),
            rule_id: rule_id.clone(),
            stratum: *stratum,
            round: *round,
            bindings: bindings
                .iter()
                .map(|(k, v)| (k.clone(), JsonTerm::from_rdf_term(v)))
                .collect(),
            premises: premises.iter().map(proof_node_to_dto).collect(),
            negative_guards: negative_guards
                .iter()
                .map(|g: &SrlNegativeGuard| NegativeGuardDto {
                    ground_only: g.ground_only,
                    description: g.description.clone(),
                })
                .collect(),
            filter_guards: filter_guards
                .iter()
                .map(|g| FilterGuardDto {
                    kind: g.kind.clone(),
                    expression: g.expression.clone(),
                    satisfied: g.satisfied,
                })
                .collect(),
        },
    }
}
