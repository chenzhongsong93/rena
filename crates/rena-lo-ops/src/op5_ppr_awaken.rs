//! Living Ontology v2 `OP5 PprAwakenOp`：双焦点有界 PPR 与 2–4 跳双向 Beam MitM（`T-06, T-18, T-19, T-20`）。

pub use crate::awaken_dtos::{BridgeEdgeDto, DormantNodeDto, DualFocusBridgeDto, Op5Truncations};
use crate::check_cancel;
use crate::op5_csr::{build_masked_csr_graph, compute_staleness_gain, WeightedCsrGraph};
use rena_lo_spi::{lo_bad_req, AblationSpec, LoResult, MetaBindings};
use rena_rdf::term::Quad;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const PPR_ALPHA: f64 = 0.65;
const PPR_EPS: f64 = 1e-4;
const PPR_MAX_ITER: usize = 25;
const BEAM_HOP1_CAP: usize = 64;
const BEAM_HOP2_CAP: usize = 128;

/// `OP5` 完整唤醒输出（触点与全量计数在展示预算裁剪之前计算）
#[derive(Debug, Clone, Default)]
pub struct Op5AwakenOutput {
    pub dormant_nodes: Vec<DormantNodeDto>,
    pub dual_focus_bridges: Vec<DualFocusBridgeDto>,
    pub touched_entities: BTreeSet<String>,
    pub full_dormant_node_count: usize,
    pub full_bridge_count: usize,
    pub graph_node_count: usize,
    pub graph_edge_count: usize,
    pub truncations: Op5Truncations,
}

pub const DEFAULT_STALENESS_WEIGHT: f64 = 1.0;
pub const MAX_STALENESS_WEIGHT: f64 = 4.0;

/// 校验并归一化请求级 `staleness_weight`（缺省 `1.0`，限定有限值 `[0.0, 4.0]`，`-0.0 -> +0.0`）。
pub fn validate_staleness_weight(raw: Option<f64>) -> LoResult<f64> {
    let Some(w) = raw else {
        return Ok(DEFAULT_STALENESS_WEIGHT);
    };
    if !w.is_finite() || !(0.0..=MAX_STALENESS_WEIGHT).contains(&w) {
        return Err(lo_bad_req(
            "/staleness_weight",
            "invalid_request_field",
            format!(
                "staleness_weight must be finite and within [0.0, {MAX_STALENESS_WEIGHT}], got {w}"
            ),
            "finite number in [0.0, 4.0]",
        ));
    }
    Ok(if w == 0.0 { 0.0 } else { w })
}

/// `OP5` 运行参数
#[derive(Debug, Clone)]
pub struct Op5RunInput<'a> {
    pub quads: &'a [Quad],
    pub bindings: &'a MetaBindings,
    pub focus: &'a [String],
    pub target_anchors: &'a [String],
    pub cursor: u64,
    pub staleness_weight: f64,
    pub staleness_window_cursors: Option<u64>,
    pub ablation: &'a AblationSpec,
    pub max_dormant_nodes: usize,
    pub max_bridges: usize,
    pub cancel: Option<&'a AtomicBool>,
}

#[derive(Debug, Clone)]
struct BeamPath {
    seed: usize,
    nodes: Vec<usize>,
    edges: Vec<(usize, Arc<str>, usize, f64)>,
    score: f64,
}

/// 执行 `OP5 PprAwakenOp`（Mask-First CSR + 双焦点 PPR + 2–4 跳双向 Beam MitM）
pub fn run_ppr_awaken(input: &Op5RunInput<'_>) -> LoResult<Op5AwakenOutput> {
    check_cancel(input.cancel)?;
    let staleness_weight = validate_staleness_weight(Some(input.staleness_weight))?;
    if input.ablation.disable_ppr_awaken || input.focus.is_empty() {
        return Ok(Op5AwakenOutput::default());
    }

    let graph = build_masked_csr_graph(
        input.quads,
        input.bindings,
        input.focus,
        input.target_anchors,
        input.ablation,
        input.cancel,
    )?;
    if graph.node_iris.is_empty() {
        return Ok(Op5AwakenOutput::default());
    }

    let resolve_ids = |iris: &[String]| -> Vec<usize> {
        let mut s = BTreeSet::new();
        s.extend(iris.iter().filter_map(|iri| graph.node_id(iri)));
        s.into_iter().collect()
    };
    let focus_ids = resolve_ids(input.focus);
    if focus_ids.is_empty() {
        return Ok(Op5AwakenOutput {
            graph_node_count: graph.node_iris.len(),
            graph_edge_count: graph.edge_count(),
            ..Default::default()
        });
    }
    let pi_focus = run_weighted_ppr(&graph, &focus_ids, input.cancel)?;
    let target_ids = if input.ablation.disable_dual_focus_bridge {
        Vec::new()
    } else {
        resolve_ids(input.target_anchors)
    };
    let pi_target = if target_ids.is_empty() {
        vec![0.0; graph.node_iris.len()]
    } else {
        run_weighted_ppr(&graph, &target_ids, input.cancel)?
    };

    let focus_set: BTreeSet<usize> = focus_ids.iter().copied().collect();
    let mut dormant_nodes: Vec<DormantNodeDto> = Vec::new();
    for (id, iri) in graph.node_iris.iter().enumerate() {
        if focus_set.contains(&id) {
            continue;
        }
        let pf = pi_focus[id];
        let pt = pi_target[id];
        if pf <= 1e-9 && pt <= 1e-9 {
            continue;
        }
        let gamma =
            compute_staleness_gain(id, &graph, input.cursor, input.staleness_window_cursors);
        let base_ppr = if target_ids.is_empty() {
            pf
        } else {
            pf + 0.5 * pt + (pf * pt).sqrt()
        };
        let score = base_ppr * (1.0 + staleness_weight * gamma);
        dormant_nodes.push(DormantNodeDto {
            iri: iri.clone(),
            score,
            ppr_focus: pf,
            ppr_target: pt,
            staleness_gain: gamma,
            last_cursor: graph.node_last_cursor[id],
        });
    }

    dormant_nodes.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.iri.cmp(&b.iri)));
    let (mut dual_focus_bridges, beam_pruned) = if !target_ids.is_empty() {
        find_dual_focus_bridges(
            &graph,
            &focus_ids,
            &target_ids,
            &pi_focus,
            &pi_target,
            input.cancel,
        )?
    } else {
        (Vec::new(), false)
    };

    // 先在未受展示预算裁剪的完整休眠点与桥梁集合上统计触点与语义计数（BUG-LO-04）
    let full_dormant_node_count = dormant_nodes.len();
    let full_bridge_count = dual_focus_bridges.len();
    let mut touched_entities = BTreeSet::new();
    for n in &dormant_nodes {
        touched_entities.insert(n.iri.clone());
    }
    for br in &dual_focus_bridges {
        for iri in &br.nodes {
            touched_entities.insert(iri.clone());
        }
    }

    let mut truncations = Op5Truncations {
        ppr_beam_pruned: beam_pruned,
        ..Default::default()
    };
    if input.max_dormant_nodes > 0 && dormant_nodes.len() > input.max_dormant_nodes {
        dormant_nodes.truncate(input.max_dormant_nodes);
        truncations.dormant_nodes_capped = true;
    }
    if input.max_bridges > 0 && dual_focus_bridges.len() > input.max_bridges {
        dual_focus_bridges.truncate(input.max_bridges);
        truncations.ppr_bridges_capped = true;
    }

    Ok(Op5AwakenOutput {
        dormant_nodes,
        dual_focus_bridges,
        touched_entities,
        full_dormant_node_count,
        full_bridge_count,
        graph_node_count: graph.node_iris.len(),
        graph_edge_count: graph.edge_count(),
        truncations,
    })
}

fn run_weighted_ppr(
    graph: &WeightedCsrGraph,
    seeds: &[usize],
    cancel: Option<&AtomicBool>,
) -> LoResult<Vec<f64>> {
    let n = graph.node_iris.len();
    let mut pi = vec![0.0; n];
    let seed_weight = 1.0 / (seeds.len() as f64);
    for &s in seeds {
        pi[s] = seed_weight;
    }

    let mut next = vec![0.0; n];
    for _ in 0..PPR_MAX_ITER {
        check_cancel(cancel)?;
        next.fill(0.0);
        for &s in seeds {
            next[s] += PPR_ALPHA * seed_weight;
        }
        for (u, &pu) in pi.iter().enumerate() {
            if pu <= 1e-12 || graph.deg_sum[u] <= 0.0 {
                continue;
            }
            let scale = (1.0 - PPR_ALPHA) * pu / graph.deg_sum[u];
            for e in &graph.adj[u] {
                next[e.to] += scale * e.weight;
            }
        }
        let l1_diff: f64 = pi.iter().zip(next.iter()).map(|(a, b)| (a - b).abs()).sum();
        std::mem::swap(&mut pi, &mut next);
        if l1_diff < PPR_EPS {
            break;
        }
    }
    Ok(pi)
}

fn find_dual_focus_bridges(
    graph: &WeightedCsrGraph,
    focus_ids: &[usize],
    target_ids: &[usize],
    pi_focus: &[f64],
    pi_target: &[f64],
    cancel: Option<&AtomicBool>,
) -> LoResult<(Vec<DualFocusBridgeDto>, bool)> {
    let (fwd, fwd_pruned) = expand_beam_paths(graph, focus_ids, pi_target, cancel)?;
    let (bwd, bwd_pruned) = expand_beam_paths(graph, target_ids, pi_focus, cancel)?;

    let mut bwd_by_tip: BTreeMap<usize, Vec<&BeamPath>> = BTreeMap::new();
    for p in &bwd {
        if let Some(&tip) = p.nodes.last() {
            bwd_by_tip.entry(tip).or_default().push(p);
        }
    }

    let mut seen_signatures: BTreeSet<Vec<usize>> = BTreeSet::new();
    let mut bridges: Vec<DualFocusBridgeDto> = Vec::new();

    for fp in &fwd {
        check_cancel(cancel)?;
        let Some(&mid) = fp.nodes.last() else {
            continue;
        };
        if graph.unbridgeable[mid] && fp.nodes.len() > 1 {
            continue;
        }
        let Some(matches) = bwd_by_tip.get(&mid) else {
            continue;
        };
        for bp in matches {
            let total_hops = fp.edges.len() + bp.edges.len();
            if !(2..=4).contains(&total_hops) {
                continue;
            }
            let mut full_nodes = fp.nodes.clone();
            let mut visited: BTreeSet<usize> = full_nodes.iter().copied().collect();
            let mut simple = true;
            for &nid in bp.nodes.iter().rev().skip(1) {
                if !visited.insert(nid) {
                    simple = false;
                    break;
                }
                full_nodes.push(nid);
            }
            if !simple || !seen_signatures.insert(full_nodes.clone()) {
                continue;
            }

            let mut full_edges: Vec<BridgeEdgeDto> = fp
                .edges
                .iter()
                .map(|(u, pred, v, w)| BridgeEdgeDto {
                    from: graph.node_iris[*u].clone(),
                    predicate: pred.to_string(),
                    to: graph.node_iris[*v].clone(),
                    weight: *w,
                })
                .collect();
            for (u, pred, v, w) in bp.edges.iter().rev() {
                full_edges.push(BridgeEdgeDto {
                    from: graph.node_iris[*v].clone(),
                    predicate: pred.to_string(),
                    to: graph.node_iris[*u].clone(),
                    weight: *w,
                });
            }

            let mid_boost = 1.0 + pi_focus[mid] + pi_target[mid];
            let score = (fp.score * bp.score * mid_boost) / (total_hops as f64);
            let node_iris: Vec<String> = full_nodes
                .iter()
                .map(|&id| graph.node_iris[id].clone())
                .collect();
            bridges.push(DualFocusBridgeDto {
                focus_seed: graph.node_iris[fp.seed].clone(),
                target_anchor: graph.node_iris[bp.seed].clone(),
                hop_count: total_hops,
                score,
                nodes: node_iris,
                edges: full_edges,
            });
        }
    }

    bridges.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.hop_count.cmp(&b.hop_count))
            .then_with(|| a.nodes.cmp(&b.nodes))
    });

    Ok((bridges, fwd_pruned || bwd_pruned))
}

fn sort_and_cap_beams(beams: &mut Vec<BeamPath>, cap: usize) -> bool {
    beams.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.nodes.cmp(&b.nodes))
    });
    if beams.len() > cap {
        beams.truncate(cap);
        return true;
    }
    false
}

fn expand_beam_paths(
    graph: &WeightedCsrGraph,
    seeds: &[usize],
    opposite_pi: &[f64],
    cancel: Option<&AtomicBool>,
) -> LoResult<(Vec<BeamPath>, bool)> {
    let mut hop1: Vec<BeamPath> = Vec::new();
    for &seed in seeds {
        for e in &graph.adj[seed] {
            if e.to != seed {
                hop1.push(BeamPath {
                    seed,
                    nodes: vec![seed, e.to],
                    edges: vec![(seed, e.predicate.clone(), e.to, e.weight)],
                    score: e.weight * (1.0 + opposite_pi[e.to]),
                });
            }
        }
    }
    let mut beam_pruned = sort_and_cap_beams(&mut hop1, BEAM_HOP1_CAP);

    let mut hop2: Vec<BeamPath> = Vec::new();
    for p in &hop1 {
        check_cancel(cancel)?;
        let tip = *p.nodes.last().unwrap_or(&p.seed);
        if graph.unbridgeable[tip] {
            continue;
        }
        for e in &graph.adj[tip] {
            if p.nodes.contains(&e.to) {
                continue;
            }
            let (mut nodes, mut edges) = (p.nodes.clone(), p.edges.clone());
            nodes.push(e.to);
            edges.push((tip, e.predicate.clone(), e.to, e.weight));
            hop2.push(BeamPath {
                seed: p.seed,
                nodes,
                edges,
                score: p.score * e.weight * (1.0 + opposite_pi[e.to]),
            });
        }
    }
    beam_pruned |= sort_and_cap_beams(&mut hop2, BEAM_HOP2_CAP);
    hop1.extend(hop2);
    Ok((hop1, beam_pruned))
}
