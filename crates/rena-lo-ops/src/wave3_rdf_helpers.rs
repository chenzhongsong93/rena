//! Living Ontology v2 Wave 3 纯 RDF 1.2 开放槽位解析序列化与领域中立断言重分类助手。

use crate::lo_parse_uint;
use crate::ripple_helpers::sha256_hex;
use rena_lo_spi::error::LoResult;
use rena_lo_spi::lo_contract::{JsonTerm, JsonTripleTerm};
use rena_lo_spi::rmeta_vocab::{
    is_rmeta_iri, LO_OPEN_SLOTS_GRAPH, LO_SYS_RECLASSIFY_TX_ID, LO_SYS_SLOT_ARCHIVED_AT,
    LO_SYS_SLOT_COLLAPSED_AT, LO_SYS_SLOT_COLLAPSED_VALUE, LO_SYS_SLOT_CURSOR, LO_SYS_SLOT_STATUS,
    RMETA_ABOUT, RMETA_BELIEF, RMETA_CANDIDATE, RMETA_COLLAPSE_GUARD, RMETA_CURSOR,
    RMETA_ENTANGLED_WITH, RMETA_FALSE, RMETA_HOLDER, RMETA_KEEP_OPEN, RMETA_ON_PROPERTY,
    RMETA_OPEN, RMETA_TRUE, RMETA_TRUTH_VALUE, RMETA_VALID_FROM, RMETA_VALID_UNTIL,
    RMETA_WORLD_TRUTH,
};
use rena_lo_spi::wave2_contract::{lo_bad_req, RippleQuadJson};
use rena_lo_spi::wave3_contract::{BeliefReclassifySpec, OpenLifecycleStatus, OpenSlotRecord};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const RDF_TYPE_IRI: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_REIFIES_IRI: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const XSD_NON_NEG_INT_IRI: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";

fn lit(s: impl Into<String>, dt_iri: Option<&str>) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: dt_iri.map(NamedNode::new),
        lang: None,
        dir: None,
    })
}

/// 将 `JsonTerm` 按标准 SPARQL / Turtle 文本渲染（仅限纯数据项与嵌套 `TripleTerm`）
pub fn format_json_term_sparql(term: &JsonTerm) -> String {
    match term {
        JsonTerm::Iri { value } => format!("<{}>", escape_iri(value)),
        JsonTerm::Bnode { id } => format!("_:{id}"),
        JsonTerm::Literal {
            lexical,
            datatype,
            lang,
            dir,
        } => {
            let esc = escape_literal(lexical);
            if let Some(l) = lang {
                if let Some(d) = dir {
                    format!("\"{esc}\"@{l}--{d}")
                } else {
                    format!("\"{esc}\"@{l}")
                }
            } else if let Some(dt) = datatype {
                format!("\"{esc}\"^^<{}>", escape_iri(dt))
            } else {
                format!("\"{esc}\"")
            }
        }
        JsonTerm::Triple { triple_term } => format!(
            "<<( {} <{}> {} )>>",
            format_json_term_sparql(&triple_term.s),
            escape_iri(&triple_term.p),
            format_json_term_sparql(&triple_term.o)
        ),
    }
}

fn escape_iri(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            c > '\u{20}' && !matches!(c, '<' | '>' | '"' | '{' | '}' | '|' | '^' | '`' | '\\')
        })
        .collect()
}

fn escape_literal(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn is_reserved_ns(iri: &str) -> bool {
    is_rmeta_iri(iri) || iri.starts_with("urn:rena:lo:") || iri.starts_with("urn:rena:sys:")
}

fn check_reclassify_triple_guard(t: &JsonTripleTerm, ptr: &str) -> LoResult<Quad> {
    let q = RippleQuadJson {
        s: t.s.clone(),
        p: t.p.clone(),
        o: t.o.clone(),
        g: None,
    }
    .to_quad(ptr)?;
    let check_term = |term: &JsonTerm, sub_ptr: String| -> LoResult<()> {
        if let JsonTerm::Iri { value } = term {
            if is_reserved_ns(value) {
                return Err(lo_bad_req(
                    sub_ptr,
                    "reserved_namespace_mutation",
                    format!("reclassify cannot mutate reserved IRI '{value}'"),
                    "domain IRI",
                ));
            }
        }
        Ok(())
    };
    check_term(&t.s, format!("{ptr}/s"))?;
    if is_reserved_ns(&t.p) {
        return Err(lo_bad_req(
            format!("{ptr}/p"),
            "reserved_namespace_mutation",
            format!("reclassify cannot mutate reserved predicate '{}'", t.p),
            "domain predicate IRI",
        ));
    }
    check_term(&t.o, format!("{ptr}/o"))?;
    Ok(q)
}

/// 生成领域中立断言重分类 `(adds, deletes)` 四元组：
/// 撤回旧客观断言并标记 `rmeta:worldTruth rmeta:False`（禁附 `validUntil`），
/// 为各历史观测视角保留带 `validFrom`/`validUntil` 半开窗口的 `rmeta:Belief`，并写入可选新断言。
pub fn build_reclassify_to_belief_quads(
    spec: &BeliefReclassifySpec,
    target_graph: Option<&NamedNode>,
    tx_prefix: &str,
) -> LoResult<(Vec<Quad>, Vec<Quad>)> {
    let mut old_q = check_reclassify_triple_guard(&spec.retract_triple, "/retract_triple")?;
    old_q.g = target_graph.cloned();
    if let Some(vf) = spec.valid_from_cursor {
        if vf >= spec.cursor {
            return Err(lo_bad_req(
                "/valid_from_cursor",
                "invalid_reclassify_window",
                format!(
                    "valid_from_cursor ({vf}) must be strictly less than cursor ({})",
                    spec.cursor
                ),
                "valid_from_cursor < cursor",
            ));
        }
    }
    let mut seen_holders = BTreeSet::new();
    let mut holders = Vec::new();
    for (idx, h) in spec.belief_holders.iter().enumerate() {
        let ht = h.trim();
        if ht.is_empty() || !ht.contains(':') || is_reserved_ns(ht) {
            return Err(lo_bad_req(
                format!("/belief_holders/{idx}"),
                "invalid_belief_holder",
                format!("invalid or reserved perspective IRI '{h}'"),
                "valid non-reserved perspective IRI",
            ));
        }
        if seen_holders.insert(ht.to_string()) {
            holders.push(ht.to_string());
        }
    }

    let digest = sha256_hex(
        format!(
            "{tx_prefix}:{}",
            serde_json::to_string(spec).unwrap_or_default()
        )
        .as_bytes(),
    );
    let short_id = &digest[..12];
    let tx_id_val = if tx_prefix.is_empty() {
        format!("reclassify-{short_id}")
    } else {
        tx_prefix.to_string()
    };
    let tt_of = |q: &Quad| {
        Term::Triple(Arc::new(TripleTerm::new(
            q.s.clone(),
            q.p.clone(),
            q.o.clone(),
        )))
    };
    let nn = |s: &str| Term::NamedNode(NamedNode::new(s));
    let cur_lit = lit(spec.cursor.to_string(), Some(XSD_NON_NEG_INT_IRI));
    let tx_lit = lit(tx_id_val, None);
    let push_props = |adds: &mut Vec<Quad>, s: &Term, props: Vec<(&str, Term)>| {
        for (p, o) in props {
            adds.push(Quad {
                g: target_graph.cloned(),
                s: s.clone(),
                p: NamedNode::new(p),
                o,
            });
        }
    };

    let old_tt = tt_of(&old_q);
    let deletes = vec![old_q];
    let mut adds = Vec::new();
    let wt_node = Term::BlankNode(format!("lo_reclassify_wt_{short_id}"));
    push_props(
        &mut adds,
        &wt_node,
        vec![
            (RDF_REIFIES_IRI, old_tt.clone()),
            (RMETA_WORLD_TRUTH, nn(RMETA_FALSE)),
            (RMETA_CURSOR, cur_lit.clone()),
            (LO_SYS_RECLASSIFY_TX_ID, tx_lit.clone()),
        ],
    );
    for (idx, h) in holders.iter().enumerate() {
        let b_node = Term::BlankNode(format!("lo_reclassify_b_{short_id}_{idx}"));
        let mut props = vec![
            (RDF_TYPE_IRI, nn(RMETA_BELIEF)),
            (RDF_REIFIES_IRI, old_tt.clone()),
            (RMETA_HOLDER, nn(h)),
            (RMETA_TRUTH_VALUE, nn(RMETA_TRUE)),
            (RMETA_VALID_UNTIL, cur_lit.clone()),
            (LO_SYS_RECLASSIFY_TX_ID, tx_lit.clone()),
        ];
        if let Some(vf) = spec.valid_from_cursor {
            props.push((
                RMETA_VALID_FROM,
                lit(vf.to_string(), Some(XSD_NON_NEG_INT_IRI)),
            ));
        }
        push_props(&mut adds, &b_node, props);
    }
    if let Some(nt) = &spec.replacement_triple {
        let mut new_q = check_reclassify_triple_guard(nt, "/replacement_triple")?;
        new_q.g = target_graph.cloned();
        let new_tt = tt_of(&new_q);
        adds.push(new_q);
        let n_node = Term::BlankNode(format!("lo_reclassify_n_{short_id}"));
        push_props(
            &mut adds,
            &n_node,
            vec![
                (RDF_REIFIES_IRI, new_tt),
                (RMETA_WORLD_TRUTH, nn(RMETA_TRUE)),
                (RMETA_CURSOR, cur_lit),
                (LO_SYS_RECLASSIFY_TX_ID, tx_lit),
            ],
        );
    }
    Ok((adds, deletes))
}

/// 从四元组视图确定性解析全部 `rmeta:Open` 槽位记录
pub fn parse_open_slot_records(quads: &[Quad]) -> Vec<OpenSlotRecord> {
    let mut by_subj: BTreeMap<String, Vec<&Quad>> = BTreeMap::new();
    for q in quads {
        by_subj.entry(slot_key_from_term(&q.s)).or_default().push(q);
    }
    let mut out = Vec::new();
    for (slot_iri, sq) in by_subj {
        let is_open = sq.iter().any(|q| {
            q.p.0 == RDF_TYPE_IRI && matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_OPEN)
        });
        if !is_open && !sq.iter().any(|q| q.p.0 == LO_SYS_SLOT_STATUS) {
            continue;
        }
        let (mut about, mut on_property, mut collapse_guard) = (None, None, None);
        let (mut candidates, mut entangled_with) = (BTreeSet::new(), BTreeSet::new());
        let mut keep_open = 1usize;
        let (mut status, mut created_cursor) = (OpenLifecycleStatus::Active, 0u64);
        let (mut collapsed_value, mut collapsed_cursor, mut archived_cursor) = (None, None, None);
        for q in sq {
            match q.p.0.as_str() {
                RMETA_ABOUT => about = Some(JsonTerm::from_rdf_term(&q.o)),
                RMETA_ON_PROPERTY => {
                    if let Term::NamedNode(n) = &q.o {
                        on_property = Some(n.0.clone());
                    }
                }
                RMETA_CANDIDATE => {
                    candidates.insert(JsonTerm::from_rdf_term(&q.o));
                }
                RMETA_KEEP_OPEN => {
                    if let Some(v) = lo_parse_uint(&q.o) {
                        keep_open = v as usize;
                    }
                }
                RMETA_COLLAPSE_GUARD => collapse_guard = term_str_value(&q.o),
                RMETA_ENTANGLED_WITH => {
                    entangled_with.insert(slot_key_from_term(&q.o));
                }
                LO_SYS_SLOT_STATUS => {
                    if let Term::Literal(l) = &q.o {
                        status = OpenLifecycleStatus::parse(&l.lexical).unwrap_or(status);
                    }
                }
                LO_SYS_SLOT_CURSOR | RMETA_CURSOR => {
                    created_cursor = lo_parse_uint(&q.o).unwrap_or(created_cursor);
                }
                LO_SYS_SLOT_COLLAPSED_VALUE => {
                    collapsed_value = Some(JsonTerm::from_rdf_term(&q.o))
                }
                LO_SYS_SLOT_COLLAPSED_AT => collapsed_cursor = lo_parse_uint(&q.o),
                LO_SYS_SLOT_ARCHIVED_AT => archived_cursor = lo_parse_uint(&q.o),
                _ => {}
            }
        }
        let (Some(about), Some(on_property)) = (about, on_property) else {
            continue;
        };
        out.push(OpenSlotRecord {
            slot_iri,
            about,
            on_property,
            candidates: candidates.into_iter().collect(),
            keep_open,
            collapse_guard,
            entangled_with: entangled_with.into_iter().collect(),
            status,
            created_cursor,
            collapsed_value,
            collapsed_cursor,
            archived_cursor,
        });
    }
    out
}

/// 将 `OpenSlotRecord` 无损序列化为 `urn:rena:lo:open_slots` 四元组
pub fn serialize_open_slot_record(rec: &OpenSlotRecord) -> Vec<Quad> {
    let g = Some(NamedNode::new(LO_OPEN_SLOTS_GRAPH));
    let s = term_from_slot_key(&rec.slot_iri);
    let mut out = Vec::new();
    let mut push = |p: &str, o: Term| {
        out.push(Quad {
            g: g.clone(),
            s: s.clone(),
            p: NamedNode::new(p),
            o,
        });
    };
    let int_lit = |v: u64| lit(v.to_string(), Some(XSD_NON_NEG_INT_IRI));
    push(RDF_TYPE_IRI, Term::NamedNode(NamedNode::new(RMETA_OPEN)));
    if let Ok(about_term) = rec.about.to_rdf_term() {
        push(RMETA_ABOUT, about_term);
    }
    push(
        RMETA_ON_PROPERTY,
        Term::NamedNode(NamedNode::new(rec.on_property.clone())),
    );
    for c in &rec.candidates {
        if let Ok(ct) = c.to_rdf_term() {
            push(RMETA_CANDIDATE, ct);
        }
    }
    push(RMETA_KEEP_OPEN, int_lit(rec.keep_open as u64));
    if let Some(guard) = &rec.collapse_guard {
        let gt = if guard.starts_with("http://")
            || guard.starts_with("https://")
            || guard.starts_with("urn:")
        {
            Term::NamedNode(NamedNode::new(guard.clone()))
        } else {
            lit(guard.clone(), None)
        };
        push(RMETA_COLLAPSE_GUARD, gt);
    }
    for ent in &rec.entangled_with {
        push(RMETA_ENTANGLED_WITH, term_from_slot_key(ent));
    }
    push(LO_SYS_SLOT_STATUS, lit(rec.status.as_str(), None));
    push(LO_SYS_SLOT_CURSOR, int_lit(rec.created_cursor));
    if let Some(cv) = &rec.collapsed_value {
        if let Ok(cvt) = cv.to_rdf_term() {
            push(LO_SYS_SLOT_COLLAPSED_VALUE, cvt);
        }
    }
    if let Some(cc) = rec.collapsed_cursor {
        push(LO_SYS_SLOT_COLLAPSED_AT, int_lit(cc));
    }
    if let Some(ac) = rec.archived_cursor {
        push(LO_SYS_SLOT_ARCHIVED_AT, int_lit(ac));
    }
    out
}

fn slot_key_from_term(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        other => format!("{other:?}"),
    }
}

pub fn term_from_slot_key(key: &str) -> Term {
    if let Some(b) = key.strip_prefix("_:") {
        Term::BlankNode(b.to_string())
    } else {
        Term::NamedNode(NamedNode::new(key))
    }
}

fn term_str_value(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        Term::Literal(l) => Some(l.lexical.clone()),
        Term::BlankNode(b) => Some(format!("_:{b}")),
        Term::Triple(_) => None,
    }
}
