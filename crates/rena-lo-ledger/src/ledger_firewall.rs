//! `EpochChangeProposal` 真实 `SrlRuleSet` AST 抗自证防火墙与全 IRI 收集器（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `HashMap / HashSet`、直接消费 `rena_owl::srl::ast::SrlRuleSet`：
//! 1. 封堵 `VERSION`/`DATA`/`{| |}`/嵌套 `TripleTerm`/非地面变量头绕过；
//! 2. 禁止在 SRL `DATA` 与 `RULE` 头内偷渡本体桥接元谓词或直写系统/`rmeta:*` 实体与 Reifier；
//! 3. 递归收集全部谓词、实体、`ReifierId::Iri` 与 `FILTER/SET` 表达式内 IRI 供 RLS 校验与作用域推导。

pub(crate) use crate::ledger_firewall_safety::collect_term_iris;
use crate::ledger_firewall_safety::{
    check_srl_heads_and_data_safety, is_reserved_system_iri, reject_nested_rmeta_or_sys_subject,
    self_licensing_err,
};
use rena_lo_spi::{
    LoError, LoResult, RMETA_IN_RULE_SET, RMETA_NS, RMETA_PROLOGUE, RMETA_RULE, RMETA_RULE_SET,
    RMETA_SRL, RMETA_SUPERSEDES, RMETA_VALID_FROM, RMETA_VALID_UNTIL,
};
use rena_lo_verify::{
    check_self_licensing_firewall, extract_authoritative_protected_predicates,
    extract_dependency_graph_from_quads, merge_dependency_graphs, ChangeSlot, FirewallDecision,
    ProposalMutation, RuleDependency,
};
use rena_owl::srl::ast::{
    AnnPat, BodyBasicElt, BodyElt, Expr, GNode, GroupElt, Path, Pred, PredObjects, ReifierId,
    SrlBlock, SrlRuleSet, Verb, RDF_TYPE as SRL_RDF_TYPE,
};
use rena_rdf::term::{Quad, Term};
use std::collections::BTreeSet;

pub(crate) const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
pub(crate) const SH_NODE_SHAPE: &str = "http://www.w3.org/ns/shacl#NodeShape";

fn collect_path_iris(path: &Path, out: &mut BTreeSet<String>) {
    match path {
        Path::Iri(n) => {
            out.insert(n.0.clone());
        }
        Path::A => {
            out.insert(SRL_RDF_TYPE.to_string());
        }
        Path::Inverse(inner) => collect_path_iris(inner, out),
        Path::Seq(parts) => {
            for p in parts {
                collect_path_iris(p, out);
            }
        }
    }
}

fn collect_pred_iris(pred: &Pred, out: &mut BTreeSet<String>, unbound: &mut bool) {
    match pred {
        Pred::Iri(n) => {
            out.insert(n.0.clone());
        }
        Pred::A => {
            out.insert(SRL_RDF_TYPE.to_string());
        }
        Pred::Var(_) => *unbound = true,
        Pred::Path(path) => collect_path_iris(path, out),
    }
}

fn collect_verb_iris(verb: &Verb, out: &mut BTreeSet<String>, unbound: &mut bool) {
    match verb {
        Verb::Iri(n) => {
            out.insert(n.0.clone());
        }
        Verb::A => {
            out.insert(SRL_RDF_TYPE.to_string());
        }
        Verb::Var(_) => *unbound = true,
    }
}

fn collect_expr_iris(expr: &Expr, preds: &mut BTreeSet<String>, ents: &mut BTreeSet<String>) {
    match expr {
        Expr::Iri(n) => {
            ents.insert(n.0.clone());
        }
        Expr::TripleTerm(tt) => {
            collect_expr_iris(&tt.s, preds, ents);
            match &tt.p {
                Expr::Iri(n) => {
                    preds.insert(n.0.clone());
                }
                other => collect_expr_iris(other, preds, ents),
            }
            collect_expr_iris(&tt.o, preds, ents);
        }
        Expr::Or(a, b)
        | Expr::And(a, b)
        | Expr::Eq(a, b)
        | Expr::Ne(a, b)
        | Expr::Lt(a, b)
        | Expr::Gt(a, b)
        | Expr::Le(a, b)
        | Expr::Ge(a, b)
        | Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b) => {
            collect_expr_iris(a, preds, ents);
            collect_expr_iris(b, preds, ents);
        }
        Expr::In {
            expr: inner, list, ..
        } => {
            collect_expr_iris(inner, preds, ents);
            for it in list {
                collect_expr_iris(it, preds, ents);
            }
        }
        Expr::Neg(a) | Expr::Pos(a) | Expr::Not(a) => collect_expr_iris(a, preds, ents),
        Expr::Builtin(_, args) => {
            for a in args {
                collect_expr_iris(a, preds, ents);
            }
        }
        Expr::Call(fn_iri, args) => {
            ents.insert(fn_iri.0.clone());
            for a in args {
                collect_expr_iris(a, preds, ents);
            }
        }
        Expr::Var(_) | Expr::Literal(_) => {}
    }
}

fn collect_anns(
    anns: &[AnnPat],
    preds: &mut BTreeSet<String>,
    ents: &mut BTreeSet<String>,
    unbound: &mut bool,
) {
    for ann in anns {
        match ann {
            AnnPat::Reifier(Some(ReifierId::Iri(n))) => {
                ents.insert(n.0.clone());
            }
            AnnPat::Block(pairs) => collect_po(pairs, preds, ents, unbound),
            AnnPat::Reifier(_) => {}
        }
    }
}

fn collect_po(
    pairs: &[PredObjects],
    preds: &mut BTreeSet<String>,
    ents: &mut BTreeSet<String>,
    unbound: &mut bool,
) {
    for pair in pairs {
        collect_pred_iris(&pair.pred, preds, unbound);
        for (obj, obj_anns) in &pair.objects {
            collect_gnode(obj, preds, ents, unbound);
            collect_anns(obj_anns, preds, ents, unbound);
        }
    }
}

fn collect_gnode(
    node: &GNode,
    preds: &mut BTreeSet<String>,
    ents: &mut BTreeSet<String>,
    unbound: &mut bool,
) {
    match node {
        GNode::Iri(n) => {
            ents.insert(n.0.clone());
        }
        GNode::Collection(items) => {
            for it in items {
                collect_gnode(it, preds, ents, unbound);
            }
        }
        GNode::BNodePlist(pairs) => collect_po(pairs, preds, ents, unbound),
        GNode::TripleTerm(tt) => {
            collect_verb_iris(&tt.p, preds, unbound);
            collect_gnode(&tt.s, preds, ents, unbound);
            collect_gnode(&tt.o, preds, ents, unbound);
        }
        GNode::Reified(rn) => {
            collect_verb_iris(&rn.pred, preds, unbound);
            collect_gnode(&rn.s, preds, ents, unbound);
            collect_gnode(&rn.o, preds, ents, unbound);
        }
        _ => {}
    }
}

fn collect_body_all(
    elts: &[BodyElt],
    pos: &mut BTreeSet<String>,
    neg: &mut BTreeSet<String>,
    ents: &mut BTreeSet<String>,
    dummy_unbound: &mut bool,
) {
    for elt in elts {
        match elt {
            BodyElt::Triples(tps) => {
                for tp in tps {
                    collect_pred_iris(&tp.pred, pos, dummy_unbound);
                    collect_gnode(&tp.s, pos, ents, dummy_unbound);
                    collect_gnode(&tp.o, pos, ents, dummy_unbound);
                    collect_anns(&tp.anns, pos, ents, dummy_unbound);
                }
            }
            BodyElt::Not { body, .. } => {
                for b in body {
                    if let BodyBasicElt::Triples(tps) = b {
                        for tp in tps {
                            collect_pred_iris(&tp.pred, neg, dummy_unbound);
                            collect_gnode(&tp.s, neg, ents, dummy_unbound);
                            collect_gnode(&tp.o, neg, ents, dummy_unbound);
                            collect_anns(&tp.anns, neg, ents, dummy_unbound);
                        }
                    }
                }
            }
            BodyElt::Group { body, .. } => {
                for g in body {
                    if let GroupElt::Triples(tps) = g {
                        for tp in tps {
                            collect_pred_iris(&tp.pred, pos, dummy_unbound);
                            collect_gnode(&tp.s, pos, ents, dummy_unbound);
                            collect_gnode(&tp.o, pos, ents, dummy_unbound);
                            collect_anns(&tp.anns, pos, ents, dummy_unbound);
                        }
                    }
                }
            }
            BodyElt::Filter(expr) | BodyElt::Assign { expr, .. } => {
                collect_expr_iris(expr, pos, ents);
            }
        }
    }
}

/// 直接从真实 `SrlRuleSet` AST 提取全部规则依赖（含 `{| ... |}` 注解块与 `BNodePlist`）、`DATA` 谓词及非地面变量头标记。
pub fn extract_srl_ast_deps(rs: &SrlRuleSet) -> (Vec<RuleDependency>, BTreeSet<String>, bool) {
    let mut rules = Vec::new();
    let mut data_preds = BTreeSet::new();
    let mut has_unbound_head = false;
    let mut body_unbound = false;
    let mut ents = BTreeSet::new();
    for (idx, blk) in rs.blocks.iter().enumerate() {
        match blk {
            SrlBlock::Data(dts) => {
                for dt in dts {
                    collect_pred_iris(&dt.pred, &mut data_preds, &mut has_unbound_head);
                    collect_gnode(&dt.s, &mut data_preds, &mut ents, &mut has_unbound_head);
                    collect_gnode(&dt.o, &mut data_preds, &mut ents, &mut has_unbound_head);
                    collect_anns(&dt.anns, &mut data_preds, &mut ents, &mut has_unbound_head);
                }
            }
            SrlBlock::Rule(r) => {
                let mut head_predicates = BTreeSet::new();
                for ht in &r.head {
                    collect_pred_iris(&ht.pred, &mut head_predicates, &mut has_unbound_head);
                    collect_gnode(
                        &ht.s,
                        &mut head_predicates,
                        &mut ents,
                        &mut has_unbound_head,
                    );
                    collect_gnode(
                        &ht.o,
                        &mut head_predicates,
                        &mut ents,
                        &mut has_unbound_head,
                    );
                    collect_anns(
                        &ht.anns,
                        &mut head_predicates,
                        &mut ents,
                        &mut has_unbound_head,
                    );
                }
                let mut positive_body_predicates = BTreeSet::new();
                let mut negative_body_predicates = BTreeSet::new();
                collect_body_all(
                    &r.body,
                    &mut positive_body_predicates,
                    &mut negative_body_predicates,
                    &mut ents,
                    &mut body_unbound,
                );
                rules.push(RuleDependency {
                    rule_id: r.id.clone().unwrap_or_else(|| format!("ast_rule_{idx}")),
                    head_predicates,
                    positive_body_predicates,
                    negative_body_predicates,
                });
            }
        }
    }
    (rules, data_preds, has_unbound_head)
}

/// 收集 `SrlRuleSet` 全部谓词 IRI 与全部实体/Reifier/`FILTER`/`SET` 表达式 IRI（供 RLS 裁剪与作用域推导）。
pub fn collect_all_srl_iris_and_predicates(
    rs: &SrlRuleSet,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut preds = BTreeSet::new();
    let mut ents = BTreeSet::new();
    let mut unbound = false;
    for blk in &rs.blocks {
        match blk {
            SrlBlock::Data(dts) => {
                for dt in dts {
                    collect_pred_iris(&dt.pred, &mut preds, &mut unbound);
                    collect_gnode(&dt.s, &mut preds, &mut ents, &mut unbound);
                    collect_gnode(&dt.o, &mut preds, &mut ents, &mut unbound);
                    collect_anns(&dt.anns, &mut preds, &mut ents, &mut unbound);
                }
            }
            SrlBlock::Rule(r) => {
                for ht in &r.head {
                    collect_pred_iris(&ht.pred, &mut preds, &mut unbound);
                    collect_gnode(&ht.s, &mut preds, &mut ents, &mut unbound);
                    collect_gnode(&ht.o, &mut preds, &mut ents, &mut unbound);
                    collect_anns(&ht.anns, &mut preds, &mut ents, &mut unbound);
                }
                let mut neg = BTreeSet::new();
                collect_body_all(&r.body, &mut preds, &mut neg, &mut ents, &mut unbound);
                preds.extend(neg);
            }
        }
    }
    (preds, ents)
}

/// 收集 `SrlRuleSet` 全部引用的谓词 IRI。
pub fn collect_all_srl_predicates(rs: &SrlRuleSet) -> BTreeSet<String> {
    collect_all_srl_iris_and_predicates(rs).0
}

/// 基于提案补丁自身 `SrlRuleSet` AST 执行抗自证防火墙（禁补丁 `DATA`、禁显式 `RULE <old_iri>` 差集相消、封死桥接元谓词与保留 IRI）。
#[allow(clippy::too_many_arguments)]
pub fn enforce_schema_proposal_firewall_with_ast(
    patch_quads: &[Quad],
    base_epoch_quads: &[Quad],
    live_business_quads: &[Quad],
    base_ruleset: Option<&SrlRuleSet>,
    _cand_ruleset: Option<&SrlRuleSet>,
    valid_from_cursor: u64,
    live_wm: u64,
) -> LoResult<()> {
    reject_nested_rmeta_or_sys_subject(patch_quads)?;
    let base_prologues = crate::ledger_rls::extract_base_rule_set_prologues(base_epoch_quads);
    let patch_rs = crate::ledger_rls::parse_patch_srl_ruleset(&base_prologues, patch_quads)?;
    if let Some(rs) = patch_rs.as_ref() {
        check_srl_heads_and_data_safety(rs)?;
    }
    let schema_meta_preds: BTreeSet<&str> = [
        RDF_TYPE,
        RMETA_IN_RULE_SET,
        RMETA_SUPERSEDES,
        RMETA_SRL,
        RMETA_PROLOGUE,
        RMETA_VALID_FROM,
        RMETA_VALID_UNTIL,
    ]
    .into_iter()
    .collect();
    let declared_schema_subjs: BTreeSet<&Term> = patch_quads
        .iter()
        .filter(|q| {
            let reserved = matches!(&q.s, Term::NamedNode(n) if is_reserved_system_iri(&n.0));
            !reserved
                && q.p.0 == RDF_TYPE
                && matches!(
                    &q.o,
                    Term::NamedNode(on)
                        if on.0 == RMETA_RULE || on.0 == RMETA_RULE_SET || on.0 == SH_NODE_SHAPE
                )
        })
        .map(|q| &q.s)
        .collect();

    let mut target_predicates_written: BTreeSet<String> = BTreeSet::new();
    for q in patch_quads {
        let mut all_iris = BTreeSet::new();
        collect_term_iris(&q.s, &mut all_iris);
        all_iris.insert(q.p.0.clone());
        collect_term_iris(&q.o, &mut all_iris);
        let mut touched_reserved = false;
        for iri in all_iris {
            if is_reserved_system_iri(&iri) {
                target_predicates_written.insert(iri);
                touched_reserved = true;
            }
        }
        let is_declared_meta =
            declared_schema_subjs.contains(&q.s) && schema_meta_preds.contains(q.p.0.as_str());
        if !touched_reserved && !is_declared_meta {
            target_predicates_written.insert(q.p.0.clone());
        }
    }

    let (base_ast_rules, _, _) = base_ruleset
        .map(extract_srl_ast_deps)
        .unwrap_or_else(|| (Vec::new(), BTreeSet::new(), false));
    let (added_rules, patch_data_preds, patch_unbound_head) = patch_rs
        .as_ref()
        .map(extract_srl_ast_deps)
        .unwrap_or_else(|| (Vec::new(), BTreeSet::new(), false));
    if patch_unbound_head {
        return Err(self_licensing_err(
            "proposal SRL rule head/annotation/DATA must not use variable predicates".into(),
        ));
    }
    for p in &patch_data_preds {
        target_predicates_written.insert(p.clone());
    }

    let mut protected = extract_authoritative_protected_predicates(
        base_epoch_quads,
        live_business_quads,
        patch_quads,
        &[],
    );
    for p in target_predicates_written
        .iter()
        .chain(patch_data_preds.iter())
        .chain(added_rules.iter().flat_map(|r| r.head_predicates.iter()))
    {
        if is_reserved_system_iri(p) || p.starts_with(RMETA_NS) {
            protected.authority_predicates.insert(p.clone());
        }
    }
    let mut base_graph = extract_dependency_graph_from_quads(base_epoch_quads, &[]);
    base_graph.rules = base_ast_rules;
    let dep_graph = merge_dependency_graphs(
        &base_graph,
        &extract_dependency_graph_from_quads(live_business_quads, base_epoch_quads),
    );
    let epoch_prologues: Vec<Quad> = base_epoch_quads
        .iter()
        .filter(|q| q.p.0 == RMETA_PROLOGUE || q.p.0 == RMETA_IN_RULE_SET)
        .cloned()
        .collect();
    let owl_ext = extract_dependency_graph_from_quads(patch_quads, &epoch_prologues);
    let proposal = ProposalMutation {
        proposal_id: "epoch_change_proposal".into(),
        slot: ChangeSlot::DeltaFactHypothesis,
        target_predicates_written,
        added_rules,
        added_sub_properties: owl_ext.sub_properties,
        added_property_chains: owl_ext.property_chains,
        added_same_as_aliases: owl_ext.same_as_aliases,
        authorized_transition: false,
        preconditions_met: false,
        resource_deducted: false,
        effective_cursor: valid_from_cursor,
        current_cursor: live_wm,
        distinguishing_expectations: Vec::new(),
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
    };
    match check_self_licensing_firewall(&proposal, &protected, &dep_graph) {
        FirewallDecision::Admitted { .. } => Ok(()),
        FirewallDecision::Rejected {
            reason_code,
            violated_predicates,
            cone_traces,
        } => Err(LoError::Structured {
            status: 422,
            code: reason_code,
            message: format!(
                "EpochChangeProposal rejected by backward protection cone: {}",
                violated_predicates.join(", ")
            ),
            details: serde_json::json!({
                "pointer": "/schema_delta_trig",
                "violated_predicates": violated_predicates,
                "cone_traces": cone_traces,
            }),
        }),
    }
}
