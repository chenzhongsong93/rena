//! `OP5` Mask-First 加权 CSR 构图与游标陈旧度加权辅助（从 `rena-lo-engine` 下沉至 `rena-lo-ops`）。

use rena_lo_spi::{AblationSpec, LoError, LoResult, MetaBindings, RMETA_BRIDGEABLE, RMETA_CURSOR};
use rena_rdf::term::{Quad, Term};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const RDFS_NS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL_NS: &str = "http://www.w3.org/2002/07/owl#";
const SHACL_NS: &str = "http://www.w3.org/ns/shacl#";
const RESERVED_LO_PREFIX: &str = "urn:rena:lo:";
const RESERVED_SYS_PREFIX: &str = "urn:rena:sys:";
const CANCEL_CHECK_INTERVAL: usize = 1024;

#[derive(Debug, Clone)]
pub struct CsrEdge {
    pub to: usize,
    pub weight: f64,
    pub predicate: Arc<str>,
}

/// Mask-First 加权无向 CSR 邻接图（谓词驻留 + 密集索引）
pub struct WeightedCsrGraph {
    pub node_iris: Vec<String>,
    pub adj: Vec<Vec<CsrEdge>>,
    pub deg_sum: Vec<f64>,
    pub node_last_cursor: Vec<Option<u64>>,
    pub node_staleness_window: Vec<u64>,
    pub unbridgeable: Vec<bool>,
}

impl WeightedCsrGraph {
    pub fn edge_count(&self) -> usize {
        self.adj.iter().map(Vec::len).sum::<usize>() / 2
    }
    pub fn node_id(&self, iri: &str) -> Option<usize> {
        self.node_iris
            .binary_search_by(|s| s.as_str().cmp(iri))
            .ok()
    }
}

pub fn build_masked_csr_graph(
    quads: &[Quad],
    bindings: &MetaBindings,
    focus: &[String],
    target_anchors: &[String],
    ablation: &AblationSpec,
    cancel: Option<&AtomicBool>,
) -> LoResult<WeightedCsrGraph> {
    let mut node_types: HashMap<Cow<'_, str>, Vec<&str>> = HashMap::new();
    let mut node_last_cursor_map: HashMap<Cow<'_, str>, u64> = HashMap::new();
    let mut unbridge: HashSet<Cow<'_, str>> = bindings
        .unbridgeable_iris
        .iter()
        .map(|s| Cow::Borrowed(s.as_str()))
        .collect();

    for (idx, q) in quads.iter().enumerate() {
        if idx % CANCEL_CHECK_INTERVAL == 0 && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return Err(LoError::Cancelled);
        }
        match q.p.0.as_str() {
            RDF_TYPE => {
                if let (Term::NamedNode(on), Some(s)) = (&q.o, node_id_cow(&q.s)) {
                    node_types.entry(s).or_default().push(&on.0);
                }
            }
            RMETA_CURSOR => {
                if let (Some(c), Some(s)) = (parse_u64(&q.o), node_id_cow(&q.s)) {
                    node_last_cursor_map
                        .entry(s)
                        .and_modify(|x| *x = (*x).max(c))
                        .or_insert(c);
                }
            }
            RMETA_BRIDGEABLE => {
                if let Term::Literal(l) = &q.o {
                    let n = l.lexical.trim();
                    if n.eq_ignore_ascii_case("false") || n == "0" {
                        if let Some(s) = node_id_cow(&q.s) {
                            unbridge.insert(s);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let seed_set: HashSet<&str> = focus
        .iter()
        .chain(target_anchors.iter())
        .map(String::as_str)
        .collect();
    let is_unb = |iri: &str| {
        unbridge.contains(iri)
            || node_types
                .get(iri)
                .is_some_and(|ts| ts.iter().any(|t| unbridge.contains(*t)))
    };
    let is_blocked = |iri: &str| !seed_set.contains(iri) && is_unb(iri);
    let sal = |p: &str| {
        if ablation.disable_salience_weighting {
            1.0
        } else {
            bindings.salience_map.get(p).copied().unwrap_or(1.0)
        }
    };

    let mut raw_edges: Vec<(Cow<'_, str>, &str, Cow<'_, str>, f64)> = Vec::new();
    let mut node_set: HashSet<Cow<'_, str>> = HashSet::new();
    for (idx, q) in quads.iter().enumerate() {
        if idx % CANCEL_CHECK_INTERVAL == 0 && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return Err(LoError::Cancelled);
        }
        let p = q.p.0.as_str();
        if p == RDF_REIFIES {
            let Term::Triple(tt) = &q.o else { continue };
            let w = sal(&tt.p.0);
            let Some(s) = (w > 0.0).then(|| node_id_cow(&q.s)).flatten() else {
                continue;
            };
            if is_blocked(&s) {
                continue;
            }
            for end in [tt.s(), tt.o()] {
                if let Some(ep) = node_id_cow(end).filter(|e| e != &s && !is_blocked(e)) {
                    node_set.insert(s.clone());
                    node_set.insert(ep.clone());
                    raw_edges.push((s.clone(), &tt.p.0, ep, w));
                }
            }
            continue;
        }
        if is_ignored_meta_predicate(p) {
            continue;
        }
        let w = sal(p);
        if w <= 0.0 {
            continue;
        }
        let (Some(s), Some(o)) = (node_id_cow(&q.s), node_id_cow(&q.o)) else {
            continue;
        };
        if s != o && !is_blocked(&s) && !is_blocked(&o) {
            node_set.insert(s.clone());
            node_set.insert(o.clone());
            raw_edges.push((s, p, o, w));
        }
    }

    let mut node_iris: Vec<String> = node_set.into_iter().map(Cow::into_owned).collect();
    node_iris.sort();
    let ids: HashMap<&str, usize> = node_iris
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    let n = node_iris.len();
    let (mut adj, mut deg_sum) = (vec![Vec::new(); n], vec![0.0; n]);
    let mut pred_cache: HashMap<&str, Arc<str>> = HashMap::new();
    for (u_iri, pred, v_iri, w) in raw_edges {
        let (u, v) = (ids[u_iri.as_ref()], ids[v_iri.as_ref()]);
        let p_arc = pred_cache
            .entry(pred)
            .or_insert_with(|| Arc::from(pred))
            .clone();
        adj[u].push(CsrEdge {
            to: v,
            weight: w,
            predicate: p_arc.clone(),
        });
        adj[v].push(CsrEdge {
            to: u,
            weight: w,
            predicate: p_arc,
        });
        deg_sum[u] += w;
        deg_sum[v] += w;
    }
    for edges in &mut adj {
        edges.sort_by(|a, b| {
            b.weight
                .total_cmp(&a.weight)
                .then_with(|| a.to.cmp(&b.to))
                .then_with(|| a.predicate.cmp(&b.predicate))
        });
    }
    let node_last_cursor: Vec<Option<u64>> = node_iris
        .iter()
        .map(|s| node_last_cursor_map.get(s.as_str()).copied())
        .collect();
    let sw = &bindings.staleness_windows;
    let node_staleness_window = if sw.is_empty() {
        Vec::new()
    } else {
        node_iris
            .iter()
            .map(|s| {
                sw.get(s.as_str()).copied().unwrap_or_else(|| {
                    node_types
                        .get(s.as_str())
                        .and_then(|ts| ts.iter().find_map(|t| sw.get(*t).copied()))
                        .unwrap_or(0)
                })
            })
            .collect()
    };
    let unbridgeable = node_iris.iter().map(|s| is_unb(s)).collect();
    Ok(WeightedCsrGraph {
        node_iris,
        adj,
        deg_sum,
        node_last_cursor,
        node_staleness_window,
        unbridgeable,
    })
}

pub fn compute_staleness_gain(
    id: usize,
    graph: &WeightedCsrGraph,
    cursor: u64,
    fallback_window: Option<u64>,
) -> f64 {
    let Some(last_c) = graph.node_last_cursor[id].filter(|&c| cursor > c) else {
        return 0.0;
    };
    let w = graph
        .node_staleness_window
        .get(id)
        .copied()
        .filter(|&v| v > 0)
        .or_else(|| fallback_window.filter(|&v| v > 0))
        .unwrap_or(0);
    if w == 0 {
        0.0
    } else {
        (((cursor - last_c) as f64) / (w as f64)).clamp(0.0, 2.0)
    }
}

fn parse_u64(t: &Term) -> Option<u64> {
    if let Term::Literal(l) = t {
        l.lexical.trim().parse().ok()
    } else {
        None
    }
}

fn is_ignored_meta_predicate(p: &str) -> bool {
    p == RDF_TYPE
        || p.starts_with(RDFS_NS)
        || p.starts_with(OWL_NS)
        || p.starts_with(SHACL_NS)
        || p.starts_with(RESERVED_LO_PREFIX)
        || p.starts_with(RESERVED_SYS_PREFIX)
}

fn node_id_cow(term: &Term) -> Option<Cow<'_, str>> {
    match term {
        Term::NamedNode(n)
            if !n.0.starts_with(RESERVED_LO_PREFIX) && !n.0.starts_with(RESERVED_SYS_PREFIX) =>
        {
            Some(Cow::Borrowed(&n.0))
        }
        Term::BlankNode(b) => Some(Cow::Owned(format!("_:{b}"))),
        _ => None,
    }
}
