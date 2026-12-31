//! `EpochChangeProposal` 抗自证安全边界校验：嵌套 `TripleTerm`、本体桥接元谓词与 `rmeta:*` / 系统保留 IRI（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `HashMap / HashSet`。

use rena_lo_spi::{LoError, LoResult, RMETA_NS};
use rena_owl::srl::ast::{AnnPat, GNode, Pred, PredObjects, ReifierId, SrlBlock, SrlRuleSet, Verb};
use rena_rdf::term::{Quad, Term};
use std::collections::BTreeSet;

const BRIDGING_META_PREDICATES: &[&str] = &[
    "http://www.w3.org/2000/01/rdf-schema#subPropertyOf",
    "http://www.w3.org/2002/07/owl#equivalentProperty",
    "http://www.w3.org/2002/07/owl#inverseOf",
    "http://www.w3.org/2002/07/owl#sameAs",
    "http://www.w3.org/2002/07/owl#propertyChainAxiom",
    "http://www.w3.org/1999/02/22-rdf-syntax-ns#first",
    "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest",
];

pub(crate) fn is_reserved_system_iri(iri: &str) -> bool {
    iri.starts_with("urn:rena:lo:") || iri.starts_with("urn:rena:sys:")
}

fn is_bridging_pred(iri: &str) -> bool {
    BRIDGING_META_PREDICATES.contains(&iri)
}

pub(crate) fn self_licensing_err(msg: String) -> LoError {
    LoError::Structured {
        status: 422,
        code: "SELF_LICENSING_VIOLATION".into(),
        message: msg,
        details: serde_json::json!({ "pointer": "/schema_delta_trig" }),
    }
}

/// 递归收集 `Term`（含任意深度嵌套 `Term::Triple`）中的全部命名节点 IRI。
pub(crate) fn collect_term_iris(term: &Term, out: &mut BTreeSet<String>) {
    match term {
        Term::NamedNode(n) => {
            out.insert(n.0.clone());
        }
        Term::Triple(tt) => {
            collect_term_iris(&tt.s, out);
            out.insert(tt.p.0.clone());
            collect_term_iris(&tt.o, out);
        }
        _ => {}
    }
}

/// 递归检查嵌套 `TripleTerm` 主语/宾语中的 `rmeta:*` / `urn:rena:lo:*` / `urn:rena:sys:*` 保留节点。
pub(crate) fn reject_nested_rmeta_or_sys_subject(quads: &[Quad]) -> LoResult<()> {
    for q in quads {
        if let Term::Triple(tt) = &q.s {
            let mut iris = BTreeSet::new();
            collect_term_iris(&tt.s, &mut iris);
            iris.insert(tt.p.0.clone());
            collect_term_iris(&tt.o, &mut iris);
            if let Some(hit) = iris
                .into_iter()
                .find(|i| i.starts_with(RMETA_NS) || is_reserved_system_iri(i))
            {
                return Err(self_licensing_err(format!(
                    "nested TripleTerm subject references reserved IRI '{hit}'"
                )));
            }
        }
        if let Term::Triple(tt) = &q.o {
            let mut iris = BTreeSet::new();
            collect_term_iris(&tt.s, &mut iris);
            iris.insert(tt.p.0.clone());
            collect_term_iris(&tt.o, &mut iris);
            if let Some(hit) = iris.into_iter().find(|i| is_reserved_system_iri(i)) {
                return Err(self_licensing_err(format!(
                    "nested TripleTerm object references reserved IRI '{hit}'"
                )));
            }
        }
    }
    Ok(())
}

fn check_head_gnode_safety(node: &GNode, is_subject: bool, ctx: &str) -> LoResult<()> {
    match node {
        GNode::Iri(n) => {
            if is_reserved_system_iri(&n.0) || (is_subject && n.0.starts_with(RMETA_NS)) {
                return Err(self_licensing_err(format!(
                    "SRL {ctx} references reserved IRI '{}'",
                    n.0
                )));
            }
            Ok(())
        }
        GNode::Collection(items) => {
            for it in items {
                check_head_gnode_safety(it, false, ctx)?;
            }
            Ok(())
        }
        GNode::BNodePlist(pairs) => check_head_po_safety(pairs, ctx),
        GNode::TripleTerm(tt) => {
            if let Verb::Iri(p) = &tt.p {
                if is_bridging_pred(&p.0)
                    || is_reserved_system_iri(&p.0)
                    || p.0.starts_with(RMETA_NS)
                {
                    return Err(self_licensing_err(format!(
                        "SRL {ctx} TripleTerm uses forbidden predicate '{}'",
                        p.0
                    )));
                }
            }
            check_head_gnode_safety(&tt.s, true, ctx)?;
            check_head_gnode_safety(&tt.o, false, ctx)
        }
        GNode::Reified(rn) => {
            if let Verb::Iri(p) = &rn.pred {
                if is_bridging_pred(&p.0)
                    || is_reserved_system_iri(&p.0)
                    || p.0.starts_with(RMETA_NS)
                {
                    return Err(self_licensing_err(format!(
                        "SRL {ctx} Reified uses forbidden predicate '{}'",
                        p.0
                    )));
                }
            }
            check_head_gnode_safety(&rn.s, true, ctx)?;
            check_head_gnode_safety(&rn.o, false, ctx)
        }
        _ => Ok(()),
    }
}

fn check_head_anns_safety(anns: &[AnnPat], ctx: &str) -> LoResult<()> {
    for ann in anns {
        match ann {
            AnnPat::Reifier(Some(ReifierId::Iri(n))) => {
                if is_reserved_system_iri(&n.0) || n.0.starts_with(RMETA_NS) {
                    return Err(self_licensing_err(format!(
                        "SRL {ctx} reifier references reserved IRI '{}'",
                        n.0
                    )));
                }
            }
            AnnPat::Block(pairs) => check_head_po_safety(pairs, ctx)?,
            AnnPat::Reifier(_) => {}
        }
    }
    Ok(())
}

fn check_head_po_safety(pairs: &[PredObjects], ctx: &str) -> LoResult<()> {
    for pair in pairs {
        if let Pred::Iri(p) = &pair.pred {
            if is_bridging_pred(&p.0) {
                return Err(self_licensing_err(format!(
                    "SRL {ctx} forbids ontology bridging predicate '{}'",
                    p.0
                )));
            }
            if is_reserved_system_iri(&p.0) || p.0.starts_with(RMETA_NS) {
                return Err(self_licensing_err(format!(
                    "SRL {ctx} references reserved predicate '{}'",
                    p.0
                )));
            }
        }
        for (obj, obj_anns) in &pair.objects {
            check_head_gnode_safety(obj, false, ctx)?;
            check_head_anns_safety(obj_anns, ctx)?;
        }
    }
    Ok(())
}

pub(crate) fn check_srl_heads_and_data_safety(rs: &SrlRuleSet) -> LoResult<()> {
    for blk in &rs.blocks {
        match blk {
            SrlBlock::Data(_) => {
                return Err(self_licensing_err(
                    "SRL DATA blocks lack cursor windowing and are forbidden in EpochChangeProposal"
                        .into(),
                ));
            }
            SrlBlock::Rule(r) => {
                for ht in &r.head {
                    if let Pred::Iri(p) = &ht.pred {
                        if is_bridging_pred(&p.0) {
                            return Err(self_licensing_err(format!(
                                "SRL RULE head forbids ontology bridging predicate '{}'",
                                p.0
                            )));
                        }
                        if is_reserved_system_iri(&p.0) || p.0.starts_with(RMETA_NS) {
                            return Err(self_licensing_err(format!(
                                "SRL RULE head references reserved predicate '{}'",
                                p.0
                            )));
                        }
                    }
                    check_head_gnode_safety(&ht.s, true, "RULE head")?;
                    check_head_gnode_safety(&ht.o, false, "RULE head")?;
                    check_head_anns_safety(&ht.anns, "RULE head")?;
                }
            }
        }
    }
    Ok(())
}
