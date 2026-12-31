//! Helpers & RDF 1.1 reification codec for branch `:quarantine` (`DEC-012`).

use crate::codec::{plain_literal, term_identity};
use crate::quarantine::branch_quarantine_graph_iri;
use crate::shacl_gate::collect_shacl_violations;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    sanitize_diagnostics_for_perspective, DiagnosticItem, PerspectiveSpec, SpiError, SpiResult,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const RDF_SUBJECT: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#subject";
const RDF_PREDICATE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate";
const RDF_OBJECT: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#object";
const WORLD_QUARANTINE_RULE: &str = "urn:rena:world-vocab:quarantineRuleId";

const XSD_FLOAT: &str = "http://www.w3.org/2001/XMLSchema#float";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";

#[derive(Default)]
pub(crate) struct QuarantineBuilder {
    pub(crate) subject: Option<String>,
    pub(crate) predicate: Option<String>,
    pub(crate) object: Option<String>,
    pub(crate) rule_id: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) json_pointer: Option<String>,
}

pub(crate) fn precheck_candidate_quad(q: &Quad) -> Option<(String, &'static str, String)> {
    if matches!(q.s, Term::Triple(_)) || matches!(q.o, Term::Triple(_)) {
        return Some((
            "DEC-012.RDF_STAR_BANNED".into(),
            "RDF_STAR_BANNED",
            "禁止向世界图写入 RDF-star Triple 项；该三元组已隔离至 :quarantine。".into(),
        ));
    }
    if let Term::Literal(lit) = &q.o {
        if let Some(dt) = &lit.datatype {
            if matches!(dt.0.as_str(), XSD_FLOAT | XSD_DOUBLE | XSD_DECIMAL) {
                let parsed = lit.lexical.trim().parse::<f64>();
                if !parsed.is_ok_and(f64::is_finite) {
                    return Some((
                        "DEC-012.NON_FINITE_LITERAL".into(),
                        "NON_FINITE_LITERAL",
                        format!("非有限或非法数值字面量 {:?} 被准入门拦截。", lit.lexical),
                    ));
                }
            }
        }
    }
    None
}

/// Guarantees zero `Term::Triple` ever touches `Dataset` named graphs (`PhysicalV1` compat).
pub(crate) fn safe_rdf11_term(t: &Term) -> Term {
    match t {
        Term::Triple(inner) => Term::Literal(plain_literal(format!(
            "triple({:?}, {:?}, {:?})",
            inner.s, inner.p, inner.o
        ))),
        other => other.clone(),
    }
}

pub(crate) fn literal_lexical(t: &Term) -> String {
    match t {
        Term::Literal(l) => l.lexical.clone(),
        other => term_identity(other),
    }
}

pub(crate) fn sanitize_single_reason(
    perspective: &PerspectiveSpec,
    reason: &str,
    hidden_secrets: &BTreeSet<String>,
) -> String {
    let diag = DiagnosticItem::new("Q", "", "R", reason, "");
    sanitize_diagnostics_for_perspective(perspective, &[diag], hidden_secrets)
        .into_iter()
        .next()
        .map(|d| d.human_message)
        .unwrap_or_default()
}

pub(crate) fn quarantine_entry_iri(
    world: &str,
    branch: &str,
    quad: &Quad,
    rule_id: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(world.as_bytes());
    h.update(b"|");
    h.update(branch.as_bytes());
    h.update(b"|");
    h.update(term_identity(&safe_rdf11_term(&quad.s)).as_bytes());
    h.update(b"|");
    h.update(quad.p.0.as_bytes());
    h.update(b"|");
    h.update(term_identity(&safe_rdf11_term(&quad.o)).as_bytes());
    h.update(b"|");
    h.update(rule_id.as_bytes());
    let digest = format!("{:x}", h.finalize());
    format!("urn:rena:quarantine:{world}:{branch}:{}", &digest[..24])
}

pub(crate) fn clear_quarantine_entry_in_tx<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    q_gn: &NamedNode,
    stmt: &Term,
) -> SpiResult<()> {
    let existing: Vec<Quad> = g.quads_in_graph(q_gn, Some(stmt), None, None).collect();
    for q in existing {
        tx.remove(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(())
}

/// Remove `:quarantine` entries in the same CAS transaction once genuinely repaired and admitted.
pub(crate) fn reconcile_quarantine_quads_in_tx<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    admitted: &[Quad],
) -> SpiResult<usize> {
    if admitted.is_empty() {
        return Ok(0);
    }
    let q_gn = NamedNode::new(branch_quarantine_graph_iri(world, branch));
    if g.graph_nonempty(&q_gn) != Some(true) {
        return Ok(0);
    }

    let mut admitted_triples = BTreeSet::new();
    let mut admitted_sp = BTreeSet::new();
    let mut admitted_subjects = BTreeSet::new();
    for q in admitted {
        let s_id = term_identity(&q.s);
        let p_iri = q.p.0.clone();
        let o_id = term_identity(&q.o);
        admitted_triples.insert((s_id.clone(), p_iri.clone(), o_id));
        admitted_sp.insert((s_id.clone(), p_iri));
        admitted_subjects.insert(s_id);
    }

    struct EntryInfo {
        subject: Option<String>,
        predicate: Option<String>,
        object: Option<String>,
        rule_id: Option<String>,
        quads: Vec<Quad>,
    }

    let mut entries: BTreeMap<String, EntryInfo> = BTreeMap::new();
    for q in g.quads_in_graph(&q_gn, None, None, None) {
        let key = term_identity(&q.s);
        let entry = entries.entry(key).or_insert_with(|| EntryInfo {
            subject: None,
            predicate: None,
            object: None,
            rule_id: None,
            quads: Vec::new(),
        });
        let val = term_identity(&q.o);
        match q.p.0.as_str() {
            RDF_SUBJECT => entry.subject = Some(val),
            RDF_PREDICATE => entry.predicate = Some(val),
            RDF_OBJECT => entry.object = Some(val),
            WORLD_QUARANTINE_RULE => entry.rule_id = Some(literal_lexical(&q.o)),
            _ => {}
        }
        entry.quads.push(q);
    }

    let mut removed_entries = 0usize;
    for entry in entries.into_values() {
        let Some(subj) = entry.subject else {
            continue;
        };
        let Some(pred) = entry.predicate else {
            continue;
        };
        let obj = entry.object.unwrap_or_default();
        let rule_id = entry.rule_id.unwrap_or_default();

        let repaired = admitted_triples.contains(&(subj.clone(), pred.clone(), obj))
            || admitted_sp.contains(&(subj.clone(), pred))
            || (rule_id.starts_with("DEC-012.SHACL.") && admitted_subjects.contains(&subj));
        if !repaired {
            continue;
        }
        for q in entry.quads {
            tx.remove(&q)
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
        removed_entries += 1;
    }
    Ok(removed_entries)
}

pub(crate) struct RejectedCandidate {
    pub(crate) quad: Quad,
    pub(crate) rule_id: String,
    pub(crate) reason: String,
    pub(crate) json_pointer: String,
}

fn push_shacl_rejected(
    idx: usize,
    q: Quad,
    rule_id: String,
    reason: String,
    raw_diags: &mut Vec<DiagnosticItem>,
    rejected: &mut Vec<RejectedCandidate>,
    hint: &str,
) {
    let json_pointer = format!("/triples/{idx}");
    raw_diags.push(DiagnosticItem::new(
        "SHACL_QUARANTINED",
        json_pointer.clone(),
        rule_id.clone(),
        reason.clone(),
        hint,
    ));
    rejected.push(RejectedCandidate {
        quad: q,
        rule_id,
        reason,
        json_pointer,
    });
}

/// Partition SHACL-violating candidate quads out of `pool` iteratively with a capped pass count.
pub(crate) fn partition_shacl_candidates<G: Graph>(
    g: &G,
    world: &str,
    existing_triples: &BTreeSet<(Term, NamedNode, Term)>,
    pool: &mut Vec<(usize, Quad)>,
    raw_diags: &mut Vec<DiagnosticItem>,
    rejected: &mut Vec<RejectedCandidate>,
) -> SpiResult<()> {
    let max_passes = pool.len().min(32);
    for pass in 0..=max_passes {
        if pool.is_empty() {
            break;
        }
        let mut merged = existing_triples.clone();
        for (_, q) in pool.iter() {
            merged.insert((q.s.clone(), q.p.clone(), q.o.clone()));
        }
        let violations = collect_shacl_violations(g, world, &merged)?;
        if violations.is_empty() {
            break;
        }
        let mut bad_focus: BTreeSet<Term> = BTreeSet::new();
        let mut msg_by_focus: BTreeMap<Term, (String, String)> = BTreeMap::new();
        for v in &violations {
            bad_focus.insert(v.focus_node.clone());
            msg_by_focus
                .entry(v.focus_node.clone())
                .or_insert_with(|| (v.component.clone(), v.message.clone()));
        }
        let prev = std::mem::take(pool);
        let mut moved_any = false;
        for (idx, q) in prev {
            if bad_focus.contains(&q.s) {
                moved_any = true;
                let (comp, detail) = msg_by_focus
                    .get(&q.s)
                    .cloned()
                    .unwrap_or_else(|| ("ConstraintComponent".into(), "SHACL violation".into()));
                let local_comp = comp.rsplit(['#', '/', ':']).next().unwrap_or("Constraint");
                let rule_id = format!("DEC-012.SHACL.{local_comp}");
                let reason = format!(
                    "主语 {} 触发 SHACL 约束（{}）：{}",
                    term_identity(&q.s),
                    local_comp,
                    detail
                );
                push_shacl_rejected(
                    idx,
                    q,
                    rule_id,
                    reason,
                    raw_diags,
                    rejected,
                    "合规主干三元组已继续准入，异常节点三元组已隔离到分支 :quarantine 图。",
                );
            } else {
                pool.push((idx, q));
            }
        }
        if !moved_any || (pass == max_passes && !pool.is_empty()) {
            // Re-check once after stripping bad_focus on final capped pass; drain remaining on persistent conflict.
            let mut post_merged = existing_triples.clone();
            for (_, q) in pool.iter() {
                post_merged.insert((q.s.clone(), q.p.clone(), q.o.clone()));
            }
            if !moved_any || !collect_shacl_violations(g, world, &post_merged)?.is_empty() {
                for (idx, q) in pool.drain(..) {
                    push_shacl_rejected(
                        idx,
                        q,
                        "DEC-012.SHACL.Constraint".to_string(),
                        "该候选三元组组触发分支 SHACL 约束冲突，已隔离。".to_string(),
                        raw_diags,
                        rejected,
                        "请修正冲突三元组属性后从 :quarantine 重新提交。",
                    );
                }
            }
            break;
        }
    }
    Ok(())
}
