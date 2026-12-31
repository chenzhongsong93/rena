//! `EpochChangeProposal` 反事实快照构建与 RDF 1.2 前缀游标过滤辅助（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、识别 `rmeta:cursor` 与 `urn:rena:lo:sys#factCursor`。

use crate::ledger_rdf_codec::RDF_REIFIES;
use rena_lo_ops::{dedup_quads_canonical, parse_u64_term};
use rena_lo_spi::{
    LO_SYS_FACT_CURSOR, RMETA_CURSOR, RMETA_SUPERSEDES, RMETA_VALID_FROM, RMETA_VALID_UNTIL,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{BTreeMap, BTreeSet};

const XSD_NON_NEG_INT: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";

pub(crate) fn non_neg_lit(v: u64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_NON_NEG_INT)),
        lang: None,
        dir: None,
    })
}

/// 仅用于 `validate_holdout` 内存态反事实回放：移除被取代旧规则/形状（满足 `rmeta-shapes.ttl` `validUntil >= 1`），
/// 并将补丁新规则/形状临时绑至 `validFrom = 0`（绝不写入持久纪元）。
pub fn build_counterfactual_holdout_quads(
    base_epoch_quads: &[Quad],
    patch_quads: &[Quad],
    superseded_old: &BTreeSet<String>,
) -> Vec<Quad> {
    let mut out: Vec<Quad> = base_epoch_quads
        .iter()
        .filter(|q| {
            if let Term::NamedNode(sn) = &q.s {
                if superseded_old.contains(&sn.0) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    for q in patch_quads {
        if q.p.0 == RMETA_VALID_FROM {
            out.push(Quad::triple(q.s.clone(), q.p.clone(), non_neg_lit(0)));
        } else if q.p.0 != RMETA_VALID_UNTIL && q.p.0 != RMETA_SUPERSEDES {
            out.push(q.clone());
        }
    }
    for q in &mut out {
        q.g = None;
    }
    dedup_quads_canonical(&mut out);
    out
}

fn contains_future_subject(term: &Term, future_only: &BTreeSet<Term>) -> bool {
    if future_only.contains(term) {
        return true;
    }
    if let Term::Triple(tt) = term {
        return contains_future_subject(tt.s.as_ref(), future_only)
            || contains_future_subject(tt.o.as_ref(), future_only);
    }
    false
}

/// 过滤游标大于 `max_cursor` 的未来事实（同时处理 `rmeta:cursor`、`urn:rena:lo:sys#factCursor` 与嵌套 RDF 1.2 `rdf:reifies <<(s p o)>>`）。
pub fn filter_quads_prefix_cursor(quads: &[Quad], max_cursor: u64) -> Vec<Quad> {
    let is_cursor_pred = |p: &str| p == RMETA_CURSOR || p == LO_SYS_FACT_CURSOR;
    let mut subject_cursors: BTreeMap<Term, Vec<u64>> = BTreeMap::new();
    for q in quads {
        if is_cursor_pred(&q.p.0) {
            if let Some(c) = parse_u64_term(&q.o) {
                subject_cursors.entry(q.s.clone()).or_default().push(c);
            }
        }
    }
    let mut triple_cursors: BTreeMap<(Term, NamedNode, Term), Vec<u64>> = BTreeMap::new();
    for q in quads {
        if q.p.0 == RDF_REIFIES {
            if let Term::Triple(tt) = &q.o {
                let base_key = (tt.s.as_ref().clone(), tt.p.clone(), tt.o.as_ref().clone());
                if let Some(cs) = subject_cursors.get(&q.s) {
                    triple_cursors
                        .entry(base_key)
                        .or_default()
                        .extend(cs.iter().copied());
                }
            }
        }
    }
    let future_only_subjects: BTreeSet<Term> = subject_cursors
        .iter()
        .filter(|(_, cs)| cs.iter().all(|&c| c > max_cursor))
        .map(|(t, _)| t.clone())
        .collect();
    quads
        .iter()
        .filter(|q| {
            if contains_future_subject(&q.s, &future_only_subjects)
                || contains_future_subject(&q.o, &future_only_subjects)
            {
                return false;
            }
            if is_cursor_pred(&q.p.0) && parse_u64_term(&q.o).is_some_and(|c| c > max_cursor) {
                return false;
            }
            let key = (q.s.clone(), q.p.clone(), q.o.clone());
            if let Some(cs) = triple_cursors.get(&key) {
                if !cs.is_empty() && cs.iter().all(|&c| c > max_cursor) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect()
}
