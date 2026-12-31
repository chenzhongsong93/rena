//! `urn:rena:lo:ledger` 与 `urn:rena:lo:proposals` Mandatory Marking RLS 裁剪、补丁 SRL 轻量解析与作用域推导（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `HashMap / HashSet`、对不可见分支/回执/提案零侧信道泄露、
//! 绝不对残缺补丁图强跑 `rmeta-shapes.ttl` 元 SHACL。

use crate::ledger_firewall::{collect_all_srl_iris_and_predicates, collect_term_iris, RDF_TYPE};
use crate::ledger_rdf_codec::{i128_lit, json_term_to_rdf_simple};
use crate::ledger_rdf_decode::DecodedLedgerState;
use rena_lo_ops::CompiledLoSnapshotFilter;
use rena_lo_spi::rls::MarkingTargetDto;
use rena_lo_spi::{
    lo_branch_graph_iri, EpochChangeProposalDto, JsonTerm, LedgerQueryResponseDto, LoError,
    LoResult, ObservationExpectation, PersistedPredictionReceiptDto, RMETA_IN_RULE_SET,
    RMETA_PROLOGUE, RMETA_RULE, RMETA_RULE_SET, RMETA_SRL,
};
use rena_owl::srl::ast::SrlRuleSet;
use rena_owl::srl::parse_ruleset;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{PrincipalMarkings, RlsPrincipalTier};
use std::collections::{BTreeMap, BTreeSet};

fn ref_graph_iri(ref_slug: &str) -> Option<NamedNode> {
    ref_slug
        .strip_prefix("branch:")
        .map(|name| NamedNode::new(lo_branch_graph_iri(name)))
}

/// 仅提取基纪元中的 `RuleSet` 类型声明与 `rmeta:prologue`，供提案补丁独立解析 SRL 前缀。
pub(crate) fn extract_base_rule_set_prologues(base_quads: &[Quad]) -> Vec<Quad> {
    let mut rs_iris = BTreeSet::new();
    for q in base_quads {
        if q.p.0 == RDF_TYPE {
            if let Term::NamedNode(on) = &q.o {
                if on.0 == RMETA_RULE_SET {
                    rs_iris.insert(q.s.clone());
                }
            }
        }
    }
    base_quads
        .iter()
        .filter(|q| q.p.0 == RMETA_PROLOGUE || (q.p.0 == RDF_TYPE && rs_iris.contains(&q.s)))
        .cloned()
        .collect()
}

/// 轻量解析提案补丁自身的 `rmeta:srl` 规则 AST（零 `MemoryDataset` 开销、零误跑元 SHACL）。
pub fn parse_patch_srl_ruleset(
    base_prologues: &[Quad],
    patch_quads: &[Quad],
) -> LoResult<Option<SrlRuleSet>> {
    let mut prologues: BTreeMap<String, String> = BTreeMap::new();
    for q in base_prologues.iter().chain(patch_quads.iter()) {
        if q.p.0 == RMETA_PROLOGUE {
            if let (Term::NamedNode(sn), Term::Literal(l)) = (&q.s, &q.o) {
                prologues.insert(sn.0.clone(), l.lexical.clone());
            }
        }
    }
    let mut typed_rules: BTreeSet<String> = BTreeSet::new();
    let mut rule_sets: BTreeMap<String, String> = BTreeMap::new();
    let mut rule_texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for q in patch_quads {
        match q.p.0.as_str() {
            RDF_TYPE => {
                if let (Term::NamedNode(sn), Term::NamedNode(on)) = (&q.s, &q.o) {
                    if on.0 == RMETA_RULE {
                        typed_rules.insert(sn.0.clone());
                    }
                }
            }
            RMETA_IN_RULE_SET => {
                if let (Term::NamedNode(sn), Term::NamedNode(on)) = (&q.s, &q.o) {
                    rule_sets.insert(sn.0.clone(), on.0.clone());
                }
            }
            RMETA_SRL => {
                if let (Term::NamedNode(sn), Term::Literal(l)) = (&q.s, &q.o) {
                    rule_texts
                        .entry(sn.0.clone())
                        .or_default()
                        .push(l.lexical.clone());
                } else {
                    return Err(LoError::SchemaParse(
                        "rmeta:srl statement must use named rule subject and literal body"
                            .to_string(),
                    ));
                }
            }
            _ => {}
        }
    }
    if typed_rules.is_empty() && rule_texts.is_empty() {
        return Ok(None);
    }
    for s in rule_texts.keys() {
        if !typed_rules.contains(s) {
            return Err(LoError::SchemaParse(format!(
                "rule '{s}' declares rmeta:srl without rdf:type rmeta:Rule"
            )));
        }
    }
    let mut combined = SrlRuleSet::default();
    for rule_iri in &typed_rules {
        let Some(bodies) = rule_texts.get(rule_iri) else {
            return Err(LoError::SchemaParse(format!(
                "rule '{rule_iri}' is missing rmeta:srl body"
            )));
        };
        if bodies.len() != 1 {
            return Err(LoError::SchemaParse(format!(
                "rule '{rule_iri}' must declare exactly one rmeta:srl body"
            )));
        }
        let pro = rule_sets
            .get(rule_iri)
            .and_then(|rs_iri| prologues.get(rs_iri))
            .map(String::as_str)
            .unwrap_or("");
        let sep = if pro.is_empty() || pro.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let src = format!("{pro}{sep}{}\n", bodies[0]);
        let parsed = parse_ruleset(&src).map_err(|e| {
            LoError::SchemaParse(format!("failed to parse patch SRL rule '{rule_iri}': {e}"))
        })?;
        combined.blocks.extend(parsed.blocks);
    }
    Ok(Some(combined))
}

/// 分支可见性检查：不可见时返回与不存在逐字节同构的 Oracle-Free `404`。
pub fn check_ref_visible(
    filter: Option<&CompiledLoSnapshotFilter>,
    ref_slug: &str,
) -> LoResult<()> {
    if let (Some(flt), Some(name)) = (filter, ref_slug.strip_prefix("branch:")) {
        if !flt.is_branch_visible(name) {
            return Err(LoError::NotFound(format!("branch '{name}' not found")));
        }
    }
    Ok(())
}

/// 单条预测回执可见性判定（涵盖分支图、`target_subject`、预期谓词/宾语与 `observed_payload_json`）。
pub fn is_receipt_visible(
    filter: &CompiledLoSnapshotFilter,
    rcpt: &PersistedPredictionReceiptDto,
) -> bool {
    if let Some(name) = rcpt.target_ref.strip_prefix("branch:") {
        if !filter.is_branch_visible(name) {
            return false;
        }
    }
    let g = ref_graph_iri(&rcpt.target_ref);
    let obj = match &rcpt.expectation {
        ObservationExpectation::ExactTerm { expected, .. } => json_term_to_rdf_simple(expected),
        ObservationExpectation::NumericBandMicros { target_micros, .. } => i128_lit(*target_micros),
    };
    let probe = Quad {
        g: g.clone(),
        s: Term::NamedNode(NamedNode::new(rcpt.target_subject_iri.clone())),
        p: NamedNode::new(rcpt.expectation.predicate_iri().to_string()),
        o: obj,
    };
    if !filter.is_merged_quad_visible(&probe) {
        return false;
    }
    if let Some(raw_obs) = &rcpt.observed_payload_json {
        if let Ok(jt) = serde_json::from_str::<JsonTerm>(raw_obs) {
            let obs_probe = Quad {
                g,
                s: Term::NamedNode(NamedNode::new(rcpt.target_subject_iri.clone())),
                p: NamedNode::new(rcpt.expectation.predicate_iri().to_string()),
                o: json_term_to_rdf_simple(&jt),
            };
            if !filter.is_merged_quad_visible(&obs_probe) {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// 经 Mandatory Marking RLS 裁剪账本查询视图与聚合计数（消除 `all_visible` 计数突降 1-bit 侧信道）。
pub fn filter_ledger_for_rls(
    mut resp: LedgerQueryResponseDto,
    state: &DecodedLedgerState,
    filter: Option<&CompiledLoSnapshotFilter>,
    caller: &PrincipalMarkings,
) -> LedgerQueryResponseDto {
    let Some(flt) = filter else {
        return resp;
    };
    if !flt.policy().marking_policy_enabled {
        return resp;
    }
    let unrestricted_admin =
        caller.tier == RlsPrincipalTier::SystemAdmin && caller.deny_markings.is_empty();
    let visible_receipt_ids: BTreeSet<String> = state
        .receipts
        .values()
        .filter(|r| is_receipt_visible(flt, r))
        .map(|r| r.receipt_id.clone())
        .collect();
    resp.receipts
        .retain(|r| visible_receipt_ids.contains(&r.receipt_id));
    resp.residuals
        .retain(|n| visible_receipt_ids.contains(&n.receipt_id));
    if !unrestricted_admin {
        let mut vis_mechs = BTreeSet::new();
        let mut vis_assumps = BTreeSet::new();
        let mut vis_facts = BTreeSet::new();
        for rid in &visible_receipt_ids {
            if let Some(rcpt) = state.receipts.get(rid) {
                if let Some(mid) = &rcpt.mechanism_id {
                    vis_mechs.insert(mid.clone());
                }
                for a in &rcpt.dependent_assumptions {
                    vis_assumps.insert(a.clone());
                }
                vis_facts.insert(rcpt.expectation.predicate_iri().to_string());
            }
        }
        resp.mechanism_count = vis_mechs.len();
        resp.assumption_count = vis_assumps.len();
        resp.edge_count = state
            .edges
            .iter()
            .filter(|e| {
                e.mechanism_id
                    .as_ref()
                    .is_some_and(|m| vis_mechs.contains(m))
            })
            .count();
        resp.nogood_count = state
            .nogoods
            .values()
            .filter(|ng| {
                !ng.assumptions.is_empty() && ng.assumptions.iter().all(|a| vis_assumps.contains(a))
            })
            .count();
        resp.verified_fact_count = state
            .verified_facts
            .iter()
            .filter(|f| vis_facts.contains(*f))
            .count();
    }
    resp
}

/// 由服务端依据活跃 RLS 策略自动推导提案补丁触及的安全域标记（禁客户端漏报）。
pub fn derive_server_security_scopes(
    filter: Option<&CompiledLoSnapshotFilter>,
    patch_quads: &[Quad],
    patch_ruleset: Option<&SrlRuleSet>,
) -> BTreeSet<String> {
    let mut scopes = BTreeSet::new();
    let Some(flt) = filter else {
        return scopes;
    };
    let policy = flt.policy();
    if !policy.marking_policy_enabled {
        return scopes;
    }
    if let Some(def) = &policy.default_required_marking {
        if !patch_quads.is_empty() {
            scopes.insert(def.clone());
        }
    }
    let mut all_preds = BTreeSet::new();
    let mut all_iris = BTreeSet::new();
    let mut all_graphs = BTreeSet::new();
    for q in patch_quads {
        if let Some(g) = &q.g {
            all_graphs.insert(g.0.clone());
        }
        all_preds.insert(q.p.0.clone());
        collect_term_iris(&q.s, &mut all_iris);
        all_iris.insert(q.p.0.clone());
        collect_term_iris(&q.o, &mut all_iris);
    }
    if let Some(rs) = patch_ruleset {
        let (sp, se) = collect_all_srl_iris_and_predicates(rs);
        all_preds.extend(sp.iter().cloned());
        all_iris.extend(sp);
        all_iris.extend(se);
    }
    for rule in &policy.rules {
        let hit = match &rule.target {
            MarkingTargetDto::NamedGraph { graph_iri } => {
                all_graphs.contains(graph_iri) || all_iris.contains(graph_iri)
            }
            MarkingTargetDto::Predicate { predicate_iri } => {
                all_preds.contains(predicate_iri) || all_iris.contains(predicate_iri)
            }
            MarkingTargetDto::Entity { entity_iri } => all_iris.contains(entity_iri),
            MarkingTargetDto::Branch { .. } => false,
            MarkingTargetDto::Triple { reifier_iri, p, .. } => {
                reifier_iri.as_deref().is_some_and(|r| all_iris.contains(r))
                    || p.as_deref().is_some_and(|pr| all_preds.contains(pr))
                    || rule.target.as_triple_parts().is_some_and(|(_, s, pr, o)| {
                        let ts = json_term_to_rdf_simple(s);
                        let to = json_term_to_rdf_simple(o);
                        patch_quads
                            .iter()
                            .any(|q| q.s == ts && q.p.0 == pr && q.o == to)
                    })
            }
        };
        if hit {
            scopes.extend(rule.required_markings.iter().cloned());
        }
    }
    scopes
}

/// 校验单个 `EpochChangeProposal` 对调用方是否完全可见（覆盖 scopes、关联残差/回执、补丁四元组与 SRL 谓词/实体/表达式 IRI）。
pub fn is_proposal_visible(
    filter: Option<&CompiledLoSnapshotFilter>,
    caller: &PrincipalMarkings,
    prop: &EpochChangeProposalDto,
    decoded_ledger: &DecodedLedgerState,
    patch_quads: &[Quad],
    patch_ruleset: Option<&SrlRuleSet>,
) -> bool {
    let Some(flt) = filter else {
        return true;
    };
    if !flt.policy().marking_policy_enabled {
        return true;
    }
    for req in &prop.capability_reqs {
        for scope in &req.touched_security_scopes {
            if caller.deny_markings.contains(scope) {
                return false;
            }
            if caller.tier != RlsPrincipalTier::SystemAdmin
                && !caller.allow_markings.contains(scope)
            {
                return false;
            }
        }
    }
    for tr_id in &prop.train_residual_ids {
        let Some(note) = decoded_ledger.residuals.get(tr_id) else {
            return false;
        };
        let Some(rcpt) = decoded_ledger.receipts.get(&note.receipt_id) else {
            return false;
        };
        if !is_receipt_visible(flt, rcpt) {
            return false;
        }
    }
    for hid in &prop.holdout_receipt_ids {
        let Some(rcpt) = decoded_ledger.receipts.get(hid) else {
            return false;
        };
        if !is_receipt_visible(flt, rcpt) {
            return false;
        }
    }
    let probe_node = Term::NamedNode(NamedNode::new("urn:rena:lo:probe"));
    for q in patch_quads {
        if !flt.is_merged_quad_visible(q) {
            return false;
        }
        let mut nested_iris = BTreeSet::new();
        if matches!(&q.s, Term::Triple(_)) {
            collect_term_iris(&q.s, &mut nested_iris);
        }
        if matches!(&q.o, Term::Triple(_)) {
            collect_term_iris(&q.o, &mut nested_iris);
        }
        for iri in nested_iris {
            let p_probe = Quad::triple(
                probe_node.clone(),
                NamedNode::new(iri.clone()),
                probe_node.clone(),
            );
            let e_probe = Quad::triple(
                Term::NamedNode(NamedNode::new(iri)),
                NamedNode::new("urn:rena:lo:probe"),
                probe_node.clone(),
            );
            if !flt.is_merged_quad_visible(&p_probe) || !flt.is_merged_quad_visible(&e_probe) {
                return false;
            }
        }
    }
    if let Some(rs) = patch_ruleset {
        let (preds, entities) = collect_all_srl_iris_and_predicates(rs);
        for pred in preds {
            let p_probe = Quad::triple(
                probe_node.clone(),
                NamedNode::new(pred.clone()),
                probe_node.clone(),
            );
            let e_probe = Quad::triple(
                Term::NamedNode(NamedNode::new(pred)),
                NamedNode::new("urn:rena:lo:probe"),
                probe_node.clone(),
            );
            if !flt.is_merged_quad_visible(&p_probe) || !flt.is_merged_quad_visible(&e_probe) {
                return false;
            }
        }
        for ent in entities {
            let p_probe = Quad::triple(
                probe_node.clone(),
                NamedNode::new(ent.clone()),
                probe_node.clone(),
            );
            let e_probe = Quad::triple(
                Term::NamedNode(NamedNode::new(ent)),
                NamedNode::new("urn:rena:lo:probe"),
                probe_node.clone(),
            );
            if !flt.is_merged_quad_visible(&p_probe) || !flt.is_merged_quad_visible(&e_probe) {
                return false;
            }
        }
    }
    true
}
