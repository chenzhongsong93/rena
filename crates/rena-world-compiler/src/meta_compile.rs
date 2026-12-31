//! 领域中立的 Living Ontology v2 元元数据闭包编译器（`T-01, T-02, T-12, T-18`）。
//!
//! 职责：
//! - 从 `rmeta.ttl ∪ :schema:epoch:{n}` 四元组计算标准 RDFS / OWL 2 RL 元绑定闭包 `MetaBindings`；
//! - 全程使用 `BTreeMap` / `BTreeSet` 保证乱序三元组输入下字节级确定性等价；
//! - 严禁任何业务本地名硬编码嗅探。

use rena_lo_spi::{
    removed_rmeta_primitive_local, MetaBindings, HARD_CEILING_EXPOSURE_MAX_FANOUT,
    RMETA_BRIDGEABLE, RMETA_CHANNEL, RMETA_CO_PRESENCE, RMETA_EXPOSURE, RMETA_MAX_FANOUT,
    RMETA_MEMBERSHIP, RMETA_PERSPECTIVAL, RMETA_PERSPECTIVE, RMETA_SALIENCE, RMETA_SIGNAL,
    RMETA_STALENESS_WINDOW, RMETA_VALID_FROM, RMETA_VALID_UNTIL,
};
use rena_rdf::term::{Quad, Term};
use std::collections::{BTreeMap, BTreeSet};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const RDFS_SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const RDFS_SUBPROPERTY_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
const OWL_FUNCTIONAL_PROPERTY: &str = "http://www.w3.org/2002/07/owl#FunctionalProperty";
const OWL_PROPERTY_CHAIN_AXIOM: &str = "http://www.w3.org/2002/07/owl#propertyChainAxiom";

fn scan_term_removed_rmeta(term: &Term) -> Option<(String, &'static str)> {
    match term {
        Term::NamedNode(n) => removed_rmeta_primitive_local(&n.0).map(|loc| (n.0.clone(), loc)),
        Term::Triple(tt) => scan_term_removed_rmeta(tt.s.as_ref())
            .or_else(|| removed_rmeta_primitive_local(&tt.p.0).map(|loc| (tt.p.0.clone(), loc)))
            .or_else(|| scan_term_removed_rmeta(tt.o.as_ref())),
        _ => None,
    }
}

/// 扫描外置 Schema 四元组（含嵌套 `Term::Triple`）是否仍引用 `0.12.0` (`D2-B`) 已移除/重命名的 8 个旧 `rmeta:*` 词项。
pub fn detect_removed_rmeta_primitive(quads: &[Quad]) -> Option<(String, &'static str)> {
    for q in quads {
        if let Some(hit) = scan_term_removed_rmeta(&q.s)
            .or_else(|| removed_rmeta_primitive_local(&q.p.0).map(|loc| (q.p.0.clone(), loc)))
            .or_else(|| scan_term_removed_rmeta(&q.o))
        {
            return Some(hit);
        }
    }
    None
}

/// 从合并的元词表与业务 Schema 四元组确定性编译 `MetaBindings` 闭包（容错模式，供内部只读分析使用）。
pub fn compile_meta_bindings(quads: &[Quad]) -> MetaBindings {
    compile_meta_bindings_inner(quads, false).unwrap_or_default()
}

/// 严格模式编译 `MetaBindings`（`PR-1` 5 门安检使用：非法整数窗口、`validUntil <= validFrom`、残缺/成环 `owl:propertyChainAxiom` 列表一律拒绝）。
pub fn compile_meta_bindings_checked(quads: &[Quad]) -> Result<MetaBindings, String> {
    compile_meta_bindings_inner(quads, true)
}

fn compile_meta_bindings_inner(quads: &[Quad], strict: bool) -> Result<MetaBindings, String> {
    let mut sub_classes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut sub_props: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut parent_props: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut list_first: BTreeMap<String, String> = BTreeMap::new();
    let mut list_rest: BTreeMap<String, String> = BTreeMap::new();
    let mut chain_heads: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut valid_froms: BTreeMap<String, u64> = BTreeMap::new();
    let mut valid_untils: BTreeMap<String, u64> = BTreeMap::new();

    let mut out = MetaBindings::default();
    out.perspective_classes.insert(RMETA_PERSPECTIVE.into());
    out.copresence_props.insert(RMETA_CO_PRESENCE.into());
    out.channel_props.insert(RMETA_CHANNEL.into());
    out.membership_props.insert(RMETA_MEMBERSHIP.into());

    for q in quads {
        let Some(s_key) = node_key(&q.s) else {
            continue;
        };
        let p = q.p.0.as_str();
        match p {
            RDFS_SUBCLASS_OF => {
                if let Some(o_iri) = iri_str(&q.o) {
                    sub_classes.entry(o_iri).or_default().insert(s_key);
                }
            }
            RDFS_SUBPROPERTY_OF => {
                if let Some(o_iri) = iri_str(&q.o) {
                    sub_props
                        .entry(o_iri.clone())
                        .or_default()
                        .insert(s_key.clone());
                    parent_props.entry(s_key).or_default().insert(o_iri);
                }
            }
            RDF_TYPE => {
                if iri_str(&q.o).as_deref() == Some(OWL_FUNCTIONAL_PROPERTY) {
                    if let Term::NamedNode(n) = &q.s {
                        out.functional_properties.insert(n.0.clone());
                    }
                }
            }
            OWL_PROPERTY_CHAIN_AXIOM => {
                if let (Term::NamedNode(n), Some(head)) = (&q.s, node_key(&q.o)) {
                    chain_heads.entry(n.0.clone()).or_default().insert(head);
                }
            }
            RDF_FIRST => {
                if let Some(o_iri) = iri_str(&q.o) {
                    list_first.insert(s_key, o_iri);
                }
            }
            RDF_REST => {
                if let Some(o_key) = node_key(&q.o) {
                    list_rest.insert(s_key, o_key);
                }
            }
            RMETA_MAX_FANOUT => {
                if let (Term::NamedNode(n), Term::Literal(l)) = (&q.s, &q.o) {
                    if let Ok(raw) = l.lexical.trim().parse::<usize>() {
                        let clamped = raw.clamp(1, HARD_CEILING_EXPOSURE_MAX_FANOUT);
                        out.explicit_max_fanout
                            .entry(n.0.clone())
                            .and_modify(|cur| *cur = (*cur).min(clamped))
                            .or_insert(clamped);
                    }
                }
            }
            RMETA_BRIDGEABLE => {
                if let (Term::NamedNode(n), Term::Literal(l)) = (&q.s, &q.o) {
                    let v = l.lexical.trim();
                    if v.eq_ignore_ascii_case("false") || v == "0" {
                        out.unbridgeable_iris.insert(n.0.clone());
                    } else if strict && !v.eq_ignore_ascii_case("true") && v != "1" {
                        return Err(format!(
                            "invalid rmeta:bridgeable boolean '{}' on {}",
                            l.lexical, n.0
                        ));
                    }
                }
            }
            RMETA_PERSPECTIVAL => {
                if let (Term::NamedNode(n), Term::Literal(l)) = (&q.s, &q.o) {
                    if l.lexical.trim().eq_ignore_ascii_case("true") {
                        out.perspectival_targets.insert(n.0.clone());
                    }
                }
            }
            RMETA_SALIENCE => {
                if let (Term::NamedNode(n), Term::Literal(l)) = (&q.s, &q.o) {
                    if let Ok(v) = l.lexical.trim().parse::<f64>() {
                        if v.is_finite() && v >= 0.0 {
                            out.salience_map.insert(n.0.clone(), v);
                        }
                    }
                }
            }
            RMETA_STALENESS_WINDOW => {
                if let (Term::NamedNode(n), Term::Literal(l)) = (&q.s, &q.o) {
                    if let Ok(w) = l.lexical.trim().parse::<u64>() {
                        out.staleness_windows.insert(n.0.clone(), w);
                    }
                }
            }
            RMETA_VALID_FROM => {
                if let Term::NamedNode(n) = &q.s {
                    match &q.o {
                        Term::Literal(l) => match l.lexical.trim().parse::<u64>() {
                            Ok(v) => {
                                valid_froms.insert(n.0.clone(), v);
                            }
                            Err(_) if strict => {
                                return Err(format!(
                                    "invalid rmeta:validFrom non-negative integer '{}' on {}",
                                    l.lexical, n.0
                                ));
                            }
                            Err(_) => {}
                        },
                        _ if strict => {
                            return Err(format!(
                                "rmeta:validFrom on {} must be non-negative integer literal",
                                n.0
                            ));
                        }
                        _ => {}
                    }
                }
            }
            RMETA_VALID_UNTIL => {
                if let Term::NamedNode(n) = &q.s {
                    match &q.o {
                        Term::Literal(l) => match l.lexical.trim().parse::<u64>() {
                            Ok(v) => {
                                valid_untils.insert(n.0.clone(), v);
                            }
                            Err(_) if strict => {
                                return Err(format!(
                                    "invalid rmeta:validUntil non-negative integer '{}' on {}",
                                    l.lexical, n.0
                                ));
                            }
                            Err(_) => {}
                        },
                        _ if strict => {
                            return Err(format!(
                                "rmeta:validUntil on {} must be non-negative integer literal",
                                n.0
                            ));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    expand_closure(&sub_classes, &mut out.perspective_classes);
    expand_closure(&sub_props, &mut out.copresence_props);
    expand_closure(&sub_props, &mut out.channel_props);
    expand_closure(&sub_props, &mut out.membership_props);

    let mut direct_exposure = BTreeSet::from([RMETA_EXPOSURE.to_string()]);
    expand_closure(&sub_props, &mut direct_exposure);
    for prop in direct_exposure {
        if prop != RMETA_EXPOSURE
            && !out.channel_props.contains(&prop)
            && !out.membership_props.contains(&prop)
        {
            out.copresence_props.insert(prop);
        }
    }

    // 编译 `rdfs:subPropertyOf+ rmeta:signal` 业务信号树（按确定性祖先链组织）
    let mut signal_set = BTreeSet::from([RMETA_SIGNAL.to_string()]);
    expand_closure(&sub_props, &mut signal_set);
    signal_set.remove(RMETA_SIGNAL);
    for sig in signal_set {
        let mut chain = Vec::new();
        let mut cur = sig.clone();
        let mut visited = BTreeSet::from([sig.clone()]);
        while let Some(parents) = parent_props.get(&cur) {
            let Some(next) = parents.iter().find(|p| p.as_str() != RMETA_SIGNAL) else {
                break;
            };
            if !visited.insert(next.clone()) {
                break;
            }
            chain.push(next.clone());
            cur = next.clone();
        }
        out.signal_dimensions.insert(sig, chain);
    }

    // 编译 `owl:propertyChainAxiom` RDF 链表（严格模式下拒绝残缺/成环/未以 rdf:nil 终结的链表）
    let mut chains: BTreeSet<(String, Vec<String>)> = BTreeSet::new();
    for (target_prop, heads) in chain_heads {
        for head in heads {
            let mut steps = Vec::new();
            let mut cur = head;
            let mut seen = BTreeSet::new();
            let mut terminated = false;
            while cur != RDF_NIL {
                if !seen.insert(cur.clone()) {
                    if strict {
                        return Err(format!(
                            "cyclic owl:propertyChainAxiom rdf:List on {target_prop}"
                        ));
                    }
                    break;
                }
                let Some(step_prop) = list_first.get(&cur) else {
                    if strict {
                        return Err(format!(
                            "malformed owl:propertyChainAxiom rdf:List missing rdf:first on {target_prop}"
                        ));
                    }
                    break;
                };
                steps.push(step_prop.clone());
                let Some(next) = list_rest.get(&cur) else {
                    if strict {
                        return Err(format!(
                            "malformed owl:propertyChainAxiom rdf:List missing rdf:rest on {target_prop}"
                        ));
                    }
                    break;
                };
                cur = next.clone();
            }
            if cur == RDF_NIL {
                terminated = true;
            }
            if strict && (!terminated || steps.is_empty()) {
                return Err(format!(
                    "empty or unterminated owl:propertyChainAxiom rdf:List on {target_prop}"
                ));
            }
            if !steps.is_empty() && (!strict || terminated) {
                chains.insert((target_prop.clone(), steps));
            }
        }
    }
    out.property_chains = chains.into_iter().collect();

    // 编译 `rmeta:validFrom` / `rmeta:validUntil` 有效游标窗口
    for (iri, vu) in &valid_untils {
        if strict && !valid_froms.contains_key(iri) {
            return Err(format!(
                "rmeta:validUntil on {iri} requires matching rmeta:validFrom"
            ));
        }
        if let Some(&vf) = valid_froms.get(iri) {
            if strict && *vu <= vf {
                return Err(format!(
                    "rmeta:validUntil ({vu}) must be strictly greater than rmeta:validFrom ({vf}) on {iri}"
                ));
            }
        }
    }
    for (iri, vf) in valid_froms {
        let vu = valid_untils.get(&iri).copied();
        out.validity_windows.insert(iri, (vf, vu));
    }

    Ok(out)
}

fn expand_closure(children_of: &BTreeMap<String, BTreeSet<String>>, target: &mut BTreeSet<String>) {
    let mut stack: Vec<String> = target.iter().cloned().collect();
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_of.get(&cur) {
            for k in kids {
                if target.insert(k.clone()) {
                    stack.push(k.clone());
                }
            }
        }
    }
}

fn node_key(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        Term::BlankNode(b) => Some(format!("_:{b}")),
        _ => None,
    }
}

fn iri_str(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    }
}
