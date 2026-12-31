//! Issue `#146`：CBO 五维 I/O·CPU·内存代价模型与单源 WCOJ 裁决。

use crate::algebra::{GraphName, TriplePattern, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::optimize::cbo::cardinality::{resolve_pred_counts, triple_key_vars};
use crate::optimize::cbo::{CostWeights, NodeCost};
use crate::optimize::estimate::{BindingContext, CardinalityEstimator, StatisticsProvider};
use crate::optimize::ring::{self, Ring, WCOJ_ROUTE_FACTOR};
use rena_rdf::term::NamedNode;

const MIN_SKEW_DEGREE: f64 = 16.0;
const MIN_BLOWUP_PEAK: f64 = 8_000.0;

#[inline]
fn limit_fraction(out_rows: f64, limit_hint: Option<usize>) -> f64 {
    match limit_hint {
        Some(lim) if out_rows > 0.0 => ((lim as f64) / out_rows).clamp(0.01, 1.0),
        _ => 1.0,
    }
}

pub fn cost_index_scan(
    est_rows: f64,
    is_range: bool,
    limit_hint: Option<usize>,
    w: &CostWeights,
) -> NodeCost {
    let rows = est_rows.max(0.0);
    let frac = limit_fraction(rows, limit_hint);
    let eff_rows = rows * frac;
    let seek_io = if is_range {
        w.rand_probe_io * 0.5
    } else {
        w.seq_page_io
    };
    let io = seek_io + (eff_rows / 64.0) * w.seq_page_io;
    let cpu = eff_rows * w.cpu_tuple;
    NodeCost::new(rows, seek_io, io, cpu, 0.0)
}

pub fn cost_inl_join(
    left: NodeCost,
    right: NodeCost,
    out_rows: f64,
    right_is_probeable: bool,
    keys_empty: bool,
    limit_hint: Option<usize>,
    w: &CostWeights,
) -> NodeCost {
    let l_rows = left.est_rows.max(0.0);
    let r_rows = right.est_rows.max(0.0);
    let out = out_rows.max(0.0);
    let frac = limit_fraction(out, limit_hint);

    let (probe_io, probe_cpu) = if keys_empty {
        let pairs = l_rows * r_rows;
        (
            pairs * w.seq_page_io * 0.05 + pairs * w.cross_join_penalty * 0.01,
            pairs * (w.cpu_tuple + w.cross_join_penalty * 0.02),
        )
    } else if right_is_probeable {
        let fanout = if l_rows > 0.0 {
            (out / l_rows).max(0.25)
        } else {
            0.0
        };
        (
            l_rows * w.rand_probe_io + l_rows * (fanout / 64.0) * w.seq_page_io,
            l_rows * (w.cpu_tuple + fanout * w.cpu_tuple),
        )
    } else {
        (
            l_rows * right.io_cost.max(w.rand_probe_io),
            l_rows * right.cpu_cost.max(r_rows * w.cpu_tuple),
        )
    };

    let startup = left.startup_cost;
    let io = left.io_cost * frac + probe_io * frac;
    let cpu = left.cpu_cost * frac + probe_cpu * frac;
    let mem = left.mem_cost;
    NodeCost::new(out, startup, io, cpu, mem)
}

pub fn cost_hash_join(
    left: NodeCost,
    right: NodeCost,
    out_rows: f64,
    keys_empty: bool,
    is_last_stage: bool,
    limit_hint: Option<usize>,
    w: &CostWeights,
) -> NodeCost {
    let build_rows = left.est_rows.max(0.0);
    let probe_rows = right.est_rows.max(0.0);
    let out = out_rows.max(0.0);

    let probe_frac = if is_last_stage {
        limit_fraction(out, limit_hint)
    } else {
        1.0
    };

    let build_cpu = build_rows * w.cpu_hash_build;
    let base_mem = build_rows * w.mem_row_penalty;
    let extra_mem = if build_rows > w.mem_large_build_threshold {
        (build_rows - w.mem_large_build_threshold) * w.mem_row_penalty * w.mem_large_build_factor
    } else {
        0.0
    };
    let build_mem = base_mem + extra_mem;
    let startup = left.total_cost + build_cpu + build_mem;

    let cross_pen = if keys_empty {
        build_rows * probe_rows * w.cross_join_penalty * 0.01
    } else {
        0.0
    };
    let probe_io = right.io_cost * probe_frac;
    let probe_cpu =
        (right.cpu_cost + probe_rows * w.cpu_hash_probe + out * w.cpu_tuple + cross_pen)
            * probe_frac;
    let io = left.io_cost + probe_io;
    let cpu = left.cpu_cost + build_cpu + probe_cpu;
    let mem = left.mem_cost + build_mem + right.mem_cost;
    NodeCost::new(out, startup, io, cpu, mem)
}

pub fn cost_leapfrog(
    atom_count: usize,
    est_rows: f64,
    agm_bound: f64,
    w: &CostWeights,
) -> NodeCost {
    let rows = est_rows.max(0.0);
    let work = agm_bound.max(rows).max(1.0);
    let io = (atom_count as f64) * w.wcoj_seek_cost * (1.0 + 0.5 * work.ln().max(0.0));
    let cpu = work * w.cpu_tuple * (atom_count as f64 * 0.35).max(1.0);
    let mem = (atom_count as f64) * w.mem_row_penalty;
    let startup = (atom_count as f64) * w.wcoj_seek_cost;
    NodeCost::new(rows, startup, io, cpu, mem)
}

fn est_out_fanout_and_mcv(
    stats: &dyn StatisticsProvider,
    pred: &NamedNode,
    graph: &GraphName,
) -> Option<(f64, f64)> {
    let (total, ds, _do, g_owned) = resolve_pred_counts(stats, pred, graph)?;
    let total_f = (total as f64).max(1.0);
    let ds_f = (ds as f64).max(1.0);
    let max_obj_mcv = stats
        .predicate_object_mcv_in(pred, g_owned.as_ref())
        .and_then(|m| m.first())
        .map_or(0.0, |e| e.count as f64);
    let avg_out = total_f / ds_f;
    let max_possible = (total_f - ds_f + 1.0).max(1.0);
    let hub_mcv = if max_obj_mcv >= MIN_SKEW_DEGREE {
        max_possible.min(max_obj_mcv)
    } else {
        0.0
    };
    let skew_out = if avg_out >= 4.0 {
        (avg_out * max_possible).sqrt()
    } else {
        avg_out
    };
    Some((avg_out.max(hub_mcv).max(skew_out), max_obj_mcv))
}

fn atom_pred_and_endpoints(
    atom: &TriplePattern,
) -> Option<(NamedNode, Option<&str>, Option<&str>)> {
    let PredicatePat::Iri(ref iri) = atom.p else {
        return None;
    };
    let s_var = match &atom.s {
        TermPat::Var(v) => Some(v.as_str()),
        _ => None,
    };
    let o_var = match &atom.o {
        TermPat::Var(v) => Some(v.as_str()),
        _ => None,
    };
    Some((NamedNode::new(iri.clone()), s_var, o_var))
}

fn max_skew_step_between(
    prev_atoms: &[TriplePattern],
    cur: &TriplePattern,
    stats: &dyn StatisticsProvider,
    graph: &GraphName,
) -> f64 {
    let Some((cur_p, cur_s, cur_o)) = atom_pred_and_endpoints(cur) else {
        return 0.0;
    };
    let Some((cur_out, cur_mcv)) = est_out_fanout_and_mcv(stats, &cur_p, graph) else {
        return 0.0;
    };
    let mut max_skew = 0.0f64;
    for prev in prev_atoms {
        let Some((prev_p, prev_s, prev_o)) = atom_pred_and_endpoints(prev) else {
            continue;
        };
        let Some((prev_out, prev_mcv)) = est_out_fanout_and_mcv(stats, &prev_p, graph) else {
            continue;
        };
        let pairs = [
            (prev_o, prev_mcv, cur_s, cur_out),
            (prev_o, prev_mcv, cur_o, cur_mcv),
            (prev_s, prev_out, cur_s, cur_out),
            (prev_s, prev_out, cur_o, cur_mcv),
        ];
        for (lv, l_deg, rv, r_deg) in pairs {
            if let (Some(l_name), Some(r_name)) = (lv, rv) {
                if l_name == r_name && l_deg >= MIN_SKEW_DEGREE && r_deg >= MIN_SKEW_DEGREE {
                    max_skew = max_skew.max(l_deg * r_deg);
                }
            }
        }
    }
    max_skew
}

/// 唯一单源 WCOJ 裁决：由 `cbo::dp` 与 `physical::plan_bgp::detect_routable_ring` 共同调用。
pub(crate) fn should_route_wcoj_ring(
    ring: &Ring,
    est: &dyn CardinalityEstimator,
    stats: Option<&dyn StatisticsProvider>,
    graph: &GraphName,
    allow_wcoj: bool,
    w: &CostWeights,
) -> bool {
    if !allow_wcoj || ring.atoms.len() < 3 {
        return false;
    }
    let Some(st) = stats else {
        return ring::should_route(ring, est, graph);
    };
    let bound = BindingContext::default();
    let mut prod = 1.0f64;
    let mut sum_edges = 0.0f64;
    let mut binary_peak = 0.0f64;
    let mut prev_eff_card = 0.0f64;
    let mut acc: Option<crate::optimize::Estimate> = None;
    let mut binary_cost_sum = 0.0f64;
    for (idx, atom) in ring.atoms.iter().enumerate() {
        let e = est.estimate_pattern(atom, &bound, graph);
        prod *= e.cardinality.max(0.0);
        sum_edges += e.cardinality.max(0.0);
        acc = Some(match acc {
            None => {
                binary_cost_sum += cost_index_scan(e.cardinality, false, None, w).total_cost;
                prev_eff_card = e.cardinality;
                e
            }
            Some(prev) => {
                let acc_vars: std::collections::HashSet<&str> = prev
                    .multiplicities
                    .iter()
                    .map(|(v, _)| v.0.as_str())
                    .chain(prev.var_predicates.iter().map(|(v, _)| v.0.as_str()))
                    .collect();
                let keys: Vec<Variable> = triple_key_vars(atom)
                    .into_iter()
                    .filter(|v| acc_vars.contains(v.0.as_str()))
                    .collect();
                let next = est.estimate_join(&prev, &e, &keys, graph);
                let skew = max_skew_step_between(&ring.atoms[..idx], atom, st, graph);
                let step_out = next.cardinality.max(skew);
                binary_peak = binary_peak.max(step_out);
                let l_cost = NodeCost::new(prev_eff_card, 0.0, 0.0, 0.0, 0.0);
                let r_cost = cost_index_scan(e.cardinality, false, None, w);
                let inl = cost_inl_join(l_cost, r_cost, step_out, true, keys.is_empty(), None, w);
                let hash = cost_hash_join(l_cost, r_cost, step_out, keys.is_empty(), true, None, w);
                binary_cost_sum += inl.total_cost.min(hash.total_cost);
                prev_eff_card = step_out;
                next
            }
        });
    }
    let agm = prod.sqrt();
    let binary_card = acc.map_or(f64::INFINITY, |b| b.cardinality);
    let agm_beats = matches!(
        (agm * WCOJ_ROUTE_FACTOR).partial_cmp(&binary_card),
        Some(std::cmp::Ordering::Less)
    );
    let intermediate_blowup = binary_peak >= MIN_BLOWUP_PEAK && binary_peak > sum_edges * 4.0;
    if !agm_beats && !intermediate_blowup {
        return false;
    }
    let effective_work = (sum_edges + binary_card).min(agm).max(1.0);
    let lf = cost_leapfrog(ring.atoms.len(), binary_card.min(agm), effective_work, w);
    lf.total_cost <= binary_cost_sum.max(1.0) * 1.25
}
