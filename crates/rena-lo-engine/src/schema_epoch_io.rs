//! `SchemaEpochService` 的解析、元 SHACL 校验、SRL 静态门禁与存储读取辅助（从 `schema_epoch.rs` 拆分）。

use crate::{tx_insert_quad, CONTROL_SUBJECT};
pub(crate) use rena_lo_ops::{
    bool_true_lit, cached_rmeta_quads, compute_quads_digest, non_neg_int_lit, parse_payload_quads,
    parse_u64_control_term, reject_rmeta_subject_writes, serialize_epoch_quads, str_lit_plain,
    validate_canonical_graphs, MetaOntologyIndex,
};
use rena_lo_spi::{
    schema_epoch_graph_iri, AuthorityMode, LoError, LoResult, LO_CONTROL_GRAPH,
    LO_SYS_ACTIVE_EPOCH, LO_SYS_AUTHORITY_MODE, LO_SYS_CANONICAL_GRAPH,
    LO_SYS_EPOCH_ACTIVATED_AT_STATE_GEN, RMETA_IN_RULE_SET, RMETA_PROLOGUE, RMETA_RULE,
    RMETA_SHAPES_TTL_RAW, RMETA_SRL,
};
use rena_owl::srl::ast::{BodyBasicElt, BodyElt, GroupElt, Pred, SrlRuleSet, TriplePat};
use rena_owl::srl::{check_wellformed, parse_ruleset, stratify_ruleset, Stratum};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::shape::ShapesGraph;
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

pub(crate) const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
pub(crate) const LO_SYS_EPOCH_REGISTERED: &str = "urn:rena:lo:sys#epochRegistered";

pub(crate) fn cached_rmeta_shapes() -> LoResult<&'static ShapesGraph> {
    static CACHE: OnceLock<Result<ShapesGraph, String>> = OnceLock::new();
    let res = CACHE.get_or_init(|| {
        let quads: Vec<Quad> = TurtleStarParser
            .parse(RMETA_SHAPES_TTL_RAW.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        ShapesGraph::from_quads(&quads).map_err(|e| e.to_string())
    });
    res.as_ref()
        .map_err(|e| LoError::BootSelfCheckFailed(e.clone()))
}

pub(crate) fn run_meta_shacl(
    validator: &CoreValidator,
    shapes: &ShapesGraph,
    candidate_quads: &[Quad],
    rmeta_quads: &[Quad],
) -> LoResult<rena_shacl::report::ValidationReport> {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds
            .begin_write()
            .map_err(|e| LoError::Storage(e.to_string()))?;
        for q in rmeta_quads.iter().chain(candidate_quads.iter()) {
            tx.insert(&Quad::triple(q.s.clone(), q.p.clone(), q.o.clone()))
                .map_err(|e| LoError::Storage(e.to_string()))?;
        }
        tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
    }
    let snap = ds
        .default_graph()
        .map_err(|e| LoError::Storage(e.to_string()))?;
    validator
        .validate(&snap, shapes)
        .map_err(|e| LoError::BootSelfCheckFailed(format!("SHACL validation error: {e}")))
}

pub(crate) type CompiledSrlRules = (Option<SrlRuleSet>, Vec<Stratum>, Vec<String>, Vec<String>);

/// 严格 1:1 编译 `rmeta:Rule` 与 `rmeta:srl`（禁空白节点规则、禁缺 `rmeta:srl`、禁重复 `rmeta:srl`、禁未声明类型偷带 `rmeta:srl`）
pub(crate) fn compile_srl_rules_from_quads(quads: &[Quad]) -> LoResult<CompiledSrlRules> {
    let mut prologues: BTreeMap<String, String> = BTreeMap::new();
    let mut rule_sets: BTreeMap<String, String> = BTreeMap::new();
    let mut rule_texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut typed_rule_nodes: BTreeSet<String> = BTreeSet::new();

    for q in quads {
        match q.p.0.as_str() {
            RDF_TYPE => {
                if matches!(&q.o, Term::NamedNode(on) if on.0 == RMETA_RULE) {
                    match &q.s {
                        Term::NamedNode(sn) => {
                            typed_rule_nodes.insert(sn.0.clone());
                        }
                        other => {
                            return Err(LoError::SrlRulesetError(format!(
                                "rmeta:Rule subject must be a NamedNode IRI, got {other:?}"
                            )));
                        }
                    }
                }
            }
            RMETA_PROLOGUE => {
                if let (Term::NamedNode(sn), Term::Literal(l)) = (&q.s, &q.o) {
                    if prologues.insert(sn.0.clone(), l.lexical.clone()).is_some() {
                        return Err(LoError::SrlRulesetError(format!(
                            "rmeta:RuleSet '{}' declares multiple rmeta:prologue values",
                            sn.0
                        )));
                    }
                }
            }
            RMETA_IN_RULE_SET => {
                if let (Term::NamedNode(sn), Term::NamedNode(on)) = (&q.s, &q.o) {
                    if rule_sets.insert(sn.0.clone(), on.0.clone()).is_some() {
                        return Err(LoError::SrlRulesetError(format!(
                            "rmeta:Rule '{}' declares multiple rmeta:inRuleSet bindings",
                            sn.0
                        )));
                    }
                }
            }
            RMETA_SRL => match (&q.s, &q.o) {
                (Term::NamedNode(sn), Term::Literal(l)) => {
                    rule_texts
                        .entry(sn.0.clone())
                        .or_default()
                        .push(l.lexical.clone());
                }
                (other, _) => {
                    return Err(LoError::SrlRulesetError(format!(
                        "rmeta:srl requires NamedNode subject and literal body, got {other:?}"
                    )));
                }
            },
            _ => {}
        }
    }

    // 校验 1:1 对应关系：每个 rmeta:Rule 必须恰有 1 条 rmeta:srl，且所有带 rmeta:srl 的节点必须声明为 rmeta:Rule
    for rule_iri in &typed_rule_nodes {
        match rule_texts.get(rule_iri) {
            None => {
                return Err(LoError::SrlRulesetError(format!(
                    "rmeta:Rule '{rule_iri}' is missing required rmeta:srl body"
                )));
            }
            Some(v) if v.len() > 1 => {
                return Err(LoError::SrlRulesetError(format!(
                    "rmeta:Rule '{rule_iri}' has {} rmeta:srl bodies (expected exactly 1)",
                    v.len()
                )));
            }
            _ => {}
        }
    }
    for srl_subj in rule_texts.keys() {
        if !typed_rule_nodes.contains(srl_subj) {
            return Err(LoError::SrlRulesetError(format!(
                "subject '{srl_subj}' carries rmeta:srl without declaring rdf:type rmeta:Rule"
            )));
        }
    }

    if typed_rule_nodes.is_empty() {
        return Ok((None, Vec::new(), Vec::new(), Vec::new()));
    }

    let mut rs = SrlRuleSet::default();
    let mut rule_iris: Vec<String> = Vec::new();
    for rule_iri in &typed_rule_nodes {
        let own_pro = rule_sets
            .get(rule_iri)
            .and_then(|rs_iri| prologues.get(rs_iri))
            .map(String::as_str)
            .unwrap_or("");
        let sep = if own_pro.is_empty() || own_pro.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let text = &rule_texts[rule_iri][0];
        let single_src = format!("{own_pro}{sep}{text}\n");
        let single_rs = parse_ruleset(&single_src).map_err(|e| {
            LoError::SrlRulesetError(format!("SRL parse error in '{rule_iri}': {e}"))
        })?;
        for mut blk in single_rs.blocks {
            if let rena_owl::srl::ast::SrlBlock::Rule(ref mut rule) = blk {
                if rule.id.is_none() {
                    rule.id = Some(rule_iri.clone());
                }
                rule_iris.push(rule_iri.clone());
            }
            rs.blocks.push(blk);
        }
    }
    check_wellformed(&rs)
        .map_err(|e| LoError::SrlRulesetError(format!("SRL well-formedness error: {e}")))?;
    let strata = stratify_ruleset(&rs)
        .map_err(|e| LoError::SrlRulesetError(format!("SRL stratification error: {e}")))?;

    let mut warnings = Vec::new();
    for (idx, rule) in rs.rules().enumerate() {
        if body_has_unbound_predicate(&rule.body) {
            let label = rule.id.clone().unwrap_or_else(|| format!("rule#{idx}"));
            warnings.push(format!(
                "BROAD_PREDICATE_SCAN_RULE: rule '{label}' uses variable predicate ?p; predicate pre-filter will fall back to full graph scan"
            ));
        }
    }

    Ok((Some(rs), strata, warnings, rule_iris))
}

fn triples_have_unbound_predicate(triples: &[TriplePat]) -> bool {
    triples.iter().any(|tp| matches!(tp.pred, Pred::Var(_)))
}

fn body_has_unbound_predicate(elts: &[BodyElt]) -> bool {
    for elt in elts {
        match elt {
            BodyElt::Triples(tps) if triples_have_unbound_predicate(tps) => return true,
            BodyElt::Not { body, .. }
                if body.iter().any(|b| match b {
                    BodyBasicElt::Triples(tps) => triples_have_unbound_predicate(tps),
                    BodyBasicElt::Filter(_) => false,
                }) =>
            {
                return true;
            }
            BodyElt::Group { body, .. }
                if body.iter().any(|g| match g {
                    GroupElt::Triples(tps) => triples_have_unbound_predicate(tps),
                    _ => false,
                }) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// 同一 MVCC 读快照内原子读出控制记录（严格校验唯一性与整型合法性，损坏记录不静默返 0）
pub fn read_control_state_from_graph<G: Graph>(g: &G) -> LoResult<Option<(u64, u64)>> {
    let ctrl_graph = NamedNode::new(LO_CONTROL_GRAPH);
    let subj = Term::NamedNode(NamedNode::new(CONTROL_SUBJECT));
    let active_pred = NamedNode::new(LO_SYS_ACTIVE_EPOCH);
    let act_gen_pred = NamedNode::new(LO_SYS_EPOCH_ACTIVATED_AT_STATE_GEN);

    let active_quads: Vec<Quad> = g
        .quads_in_graph(&ctrl_graph, Some(&subj), Some(&active_pred), None)
        .collect();
    if active_quads.is_empty() {
        return Ok(None);
    }
    if active_quads.len() > 1 {
        return Err(LoError::Storage(format!(
            "corrupted control graph: multiple lo:activeEpoch entries ({})",
            active_quads.len()
        )));
    }
    let epoch = parse_u64_control_term(&active_quads[0].o, "lo:activeEpoch")?;
    if epoch == 0 {
        return Err(LoError::Storage(
            "corrupted control graph: lo:activeEpoch cannot be 0".into(),
        ));
    }

    let gen_quads: Vec<Quad> = g
        .quads_in_graph(&ctrl_graph, Some(&subj), Some(&act_gen_pred), None)
        .collect();
    if gen_quads.len() != 1 {
        return Err(LoError::Storage(format!(
            "corrupted control graph: expected 1 lo:epochActivatedAtStateGen entry, got {}",
            gen_quads.len()
        )));
    }
    let act_gen = parse_u64_control_term(&gen_quads[0].o, "lo:epochActivatedAtStateGen")?;
    Ok(Some((epoch, act_gen)))
}

/// 同一 MVCC 读快照内读取指定纪元图（结合控制图注册标记，合法空纪元不报 NotFound）
pub fn read_epoch_quads_from_graph<G: Graph>(g: &G, epoch: u64) -> LoResult<Vec<Quad>> {
    let g_name = NamedNode::new(schema_epoch_graph_iri(epoch));
    let quads: Vec<Quad> = g.quads_in_graph(&g_name, None, None, None).collect();
    if !quads.is_empty() {
        return Ok(quads);
    }
    let ctrl_graph = NamedNode::new(LO_CONTROL_GRAPH);
    let epoch_node = Term::NamedNode(g_name);
    let reg_pred = NamedNode::new(LO_SYS_EPOCH_REGISTERED);
    let registered = g
        .quads_in_graph(&ctrl_graph, Some(&epoch_node), Some(&reg_pred), None)
        .next()
        .is_some();
    if registered {
        return Ok(Vec::new());
    }
    Err(LoError::NotFound(format!("schema epoch {epoch} not found")))
}

pub(crate) fn read_epoch_quads_from_dataset<D: Dataset>(
    dataset: &D,
    epoch: u64,
) -> LoResult<Vec<Quad>> {
    let g = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
    read_epoch_quads_from_graph(&g, epoch)
}

/// 读取 `urn:rena:lo:control` 中显式锁定的主权模式（未持久化返回 `None`）
pub(crate) fn read_authority_mode_explicit<G: Graph>(g: &G) -> LoResult<Option<AuthorityMode>> {
    let ctrl_graph = NamedNode::new(LO_CONTROL_GRAPH);
    let subj = Term::NamedNode(NamedNode::new(CONTROL_SUBJECT));
    let mode_pred = NamedNode::new(LO_SYS_AUTHORITY_MODE);
    let vals: Vec<AuthorityMode> = g
        .quads_in_graph(&ctrl_graph, Some(&subj), Some(&mode_pred), None)
        .filter_map(|q| match q.o {
            Term::Literal(l) if l.lexical.eq_ignore_ascii_case("rena") => Some(AuthorityMode::Rena),
            Term::Literal(l) if l.lexical.eq_ignore_ascii_case("upstream") => {
                Some(AuthorityMode::Upstream)
            }
            _ => None,
        })
        .collect();
    if vals.len() > 1 && vals.windows(2).any(|w| w[0] != w[1]) {
        return Err(LoError::Storage(
            "corrupted control graph: conflicting lo:authorityMode values".into(),
        ));
    }
    Ok(vals.into_iter().next())
}

/// 读取 `urn:rena:lo:control` 中声明的正典命名图集合
pub(crate) fn read_canonical_graphs<G: Graph>(g: &G) -> Vec<String> {
    let ctrl_graph = NamedNode::new(LO_CONTROL_GRAPH);
    let subj = Term::NamedNode(NamedNode::new(CONTROL_SUBJECT));
    let cg_pred = NamedNode::new(LO_SYS_CANONICAL_GRAPH);
    g.quads_in_graph(&ctrl_graph, Some(&subj), Some(&cg_pred), None)
        .filter_map(|q| match q.o {
            Term::NamedNode(n) => Some(n.0),
            Term::Literal(l) if !l.lexical.trim().is_empty() => Some(l.lexical.trim().to_string()),
            _ => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn write_authority_and_canonical_graphs<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    authority_mode: AuthorityMode,
    canonical_graphs: Option<&[String]>,
) -> LoResult<()> {
    let ctrl_graph = NamedNode::new(LO_CONTROL_GRAPH);
    let subj = Term::NamedNode(NamedNode::new(CONTROL_SUBJECT));
    let mode_pred = NamedNode::new(LO_SYS_AUTHORITY_MODE);
    if live_snap
        .quads_in_graph(&ctrl_graph, Some(&subj), Some(&mode_pred), None)
        .next()
        .is_none()
    {
        let label = match authority_mode {
            AuthorityMode::Upstream => "upstream",
            AuthorityMode::Rena => "rena",
        };
        tx_insert_quad(tx, &ctrl_graph, &subj, &mode_pred, str_lit_plain(label))?;
    }
    if let Some(graphs) = canonical_graphs {
        let cg_pred = NamedNode::new(LO_SYS_CANONICAL_GRAPH);
        for oq in live_snap.quads_in_graph(&ctrl_graph, Some(&subj), Some(&cg_pred), None) {
            tx.remove(&Quad {
                g: Some(ctrl_graph.clone()),
                ..oq
            })
            .map_err(|e| LoError::Storage(format!("remove old canonicalGraph failed: {e}")))?;
        }
        let mut uniq = BTreeSet::new();
        for g in graphs {
            let trimmed = g.trim();
            if !trimmed.is_empty() && uniq.insert(trimmed.to_string()) {
                tx_insert_quad(
                    tx,
                    &ctrl_graph,
                    &subj,
                    &cg_pred,
                    Term::NamedNode(NamedNode::new(trimmed.to_string())),
                )?;
            }
        }
    }
    Ok(())
}

pub(crate) fn compile_index_and_shapes(
    quads: &[Quad],
) -> (Arc<MetaOntologyIndex>, Option<Arc<ShapesGraph>>) {
    let idx = Arc::new(MetaOntologyIndex::from_epoch_quads(quads));
    let shapes = (!idx.shape_windows.is_empty())
        .then(|| ShapesGraph::from_quads(quads).ok())
        .flatten()
        .filter(|sg| !sg.shapes().is_empty())
        .map(Arc::new);
    (idx, shapes)
}
