//! Issue `#146`：`EXPLAIN` 与 `EXPLAIN ANALYZE` 全迭代 JSON 渲染单源。

use crate::algebra::GraphName;
use crate::ast::TermPat;
use crate::exec::analyze::{AnalyzeCollector, NodeAnalyzeStats};
use crate::exec::physical::{json_escape_str, PhysicalOp};
use crate::optimize::cbo::PlanCostTable;
use std::fmt::Write;

#[inline]
pub(crate) fn term_pat_json(t: &TermPat) -> String {
    match t {
        TermPat::Var(v) => format!("\"?{v}\""),
        TermPat::Iri(i) => format!("\"<{}>\"", json_escape_str(i)),
        TermPat::Literal(lex, ..) => format!("\"{}\"", json_escape_str(lex)),
        other => format!("\"{}\"", json_escape_str(&format!("{other:?}"))),
    }
}

#[inline]
pub(crate) fn graph_name_json(g: &GraphName) -> String {
    match g {
        GraphName::Default => "\"default\"".to_string(),
        GraphName::Named(n) | GraphName::DefaultSource(n) => {
            format!("\"<{}>\"", json_escape_str(&n.0))
        }
        GraphName::Variable(v) => format!("\"?{}\"", v.0),
        GraphName::Enumerate { .. } => "\"enumerate\"".to_string(),
    }
}

fn push_opt_str_list(buf: &mut String, list: &Option<Vec<String>>) {
    match list {
        None => buf.push_str("null"),
        Some(ps) => {
            buf.push('[');
            for (i, s) in ps.iter().enumerate() {
                if i > 0 {
                    buf.push(',');
                }
                let _ = write!(buf, "\"{}\"", json_escape_str(s));
            }
            buf.push(']');
        }
    }
}

fn push_var_array(buf: &mut String, vars: &[crate::algebra::Variable]) {
    buf.push('[');
    for (i, v) in vars.iter().enumerate() {
        if i > 0 {
            buf.push(',');
        }
        let _ = write!(buf, "\"?{}\"", v.0);
    }
    buf.push(']');
}

fn append_node_annotations(
    buf: &mut String,
    node_id: usize,
    costs: Option<&PlanCostTable>,
    stats: Option<&[NodeAnalyzeStats]>,
) {
    if let Some(c) = costs.and_then(|ct| ct.get(node_id)) {
        let _ = write!(
            buf,
            ",\"est_rows\":{:.2},\"cost\":{{\"startup\":{:.2},\"total\":{:.2},\"io\":{:.2},\"cpu\":{:.2},\"mem\":{:.2}}}",
            c.est_rows, c.startup_cost, c.total_cost, c.io_cost, c.cpu_cost, c.mem_cost
        );
    }
    if let Some(s) = stats.and_then(|st| st.get(node_id)) {
        let _ = write!(
            buf,
            ",\"actual_rows\":{},\"actual_time_ms\":{:.3},\"actual_loops\":{}",
            s.actual_rows,
            s.actual_time_ns as f64 / 1_000_000.0,
            s.actual_loops
        );
    }
}

enum JsonStep<'a> {
    Down(&'a PhysicalOp),
    Lit(&'static str),
    Owned(String),
    EndObj(usize),
}

fn push_unary<'a>(
    work: &mut Vec<JsonStep<'a>>,
    out: &mut String,
    id: usize,
    prefix: &str,
    child: &'a PhysicalOp,
    tail: Option<String>,
) {
    out.push_str(prefix);
    work.push(JsonStep::EndObj(id));
    if let Some(t) = tail {
        work.push(JsonStep::Owned(t));
    }
    work.push(JsonStep::Down(child));
}

fn push_binary<'a>(
    work: &mut Vec<JsonStep<'a>>,
    out: &mut String,
    id: usize,
    op_name: &str,
    left: &'a PhysicalOp,
    right: &'a PhysicalOp,
    tail: Option<String>,
) {
    let _ = write!(out, "{{\"op\":\"{op_name}\",\"left\":");
    work.push(JsonStep::EndObj(id));
    if let Some(t) = tail {
        work.push(JsonStep::Owned(t));
    }
    work.push(JsonStep::Down(right));
    work.push(JsonStep::Lit(",\"right\":"));
    work.push(JsonStep::Down(left));
}

fn emit_leaf(out: &mut String, op: &PhysicalOp) {
    match op {
        PhysicalOp::IndexScan { pattern, graph } => {
            let p_str = match &pattern.p {
                crate::ast::PredicatePat::Iri(i) => i.clone(),
                other => format!("{other:?}"),
            };
            let _ = write!(
                out,
                "{{\"op\":\"IndexScan\",\"s\":{},\"p\":\"{}\",\"o\":{},\"graph\":{}",
                term_pat_json(&pattern.s),
                json_escape_str(&p_str),
                term_pat_json(&pattern.o),
                graph_name_json(graph)
            );
        }
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            target_var,
            constraints,
            residual,
            filter_graph,
        } => {
            let _ = write!(
                out,
                "{{\"op\":\"IndexRangeScan\",\"target\":\"?{target_var}\",\"constraints\":{},\"has_residual\":{},\"s\":\"{}\",\"p\":\"{}\",\"o\":\"{}\",\"graph\":{},\"filter_graph\":{}",
                constraints.len(),
                residual.is_some(),
                json_escape_str(&format!("{:?}", pattern.s)),
                json_escape_str(&format!("{:?}", pattern.p)),
                json_escape_str(&format!("{:?}", pattern.o)),
                graph_name_json(graph),
                graph_name_json(filter_graph)
            );
        }
        PhysicalOp::KnnScan {
            node_var, k, graph, ..
        } => {
            let _ = write!(
                out,
                "{{\"op\":\"KnnScan\",\"node\":\"?{node_var}\",\"k\":{k},\"graph\":{}",
                graph_name_json(graph)
            );
        }
        PhysicalOp::KnnAnnScan {
            node_var,
            k,
            ef,
            graph,
            ..
        } => {
            let _ = write!(out, "{{\"op\":\"KnnAnnScan\",\"node\":\"?{node_var}\",\"k\":{k},\"ef\":{ef},\"graph\":{}", graph_name_json(graph));
        }
        PhysicalOp::PprScan {
            node_var,
            seeds,
            seed_var,
            damping,
            preds,
            graph,
        } => {
            let _ = write!(
                out,
                "{{\"op\":\"PprScan\",\"node\":\"?{node_var}\",\"seeds\":"
            );
            match seed_var {
                Some(sv) => {
                    let _ = write!(out, "\"?{}\"", json_escape_str(sv));
                }
                None => push_opt_str_list(out, &Some(seeds.clone())),
            }
            let _ = write!(out, ",\"damping\":{damping},\"preds\":");
            push_opt_str_list(out, preds);
            let _ = write!(out, ",\"graph\":{}", graph_name_json(graph));
        }
        PhysicalOp::ScoreScan {
            node_var,
            model,
            graph,
        } => {
            let _ = write!(
                out,
                "{{\"op\":\"ScoreScan\",\"node\":\"?{node_var}\",\"model\":\"{}\",\"graph\":{}",
                json_escape_str(model),
                graph_name_json(graph)
            );
        }
        PhysicalOp::BestCandidateScan {
            node_var,
            subject,
            predicate,
            graph,
        } => {
            let _ = write!(
                out,
                "{{\"op\":\"BestCandidateScan\",\"node\":\"?{node_var}\",\"s\":\"{}\",\"p\":\"{}\",\"graph\":{}",
                json_escape_str(&subject.0),
                json_escape_str(&predicate.0),
                graph_name_json(graph)
            );
        }
        PhysicalOp::Values { vars, .. } => {
            out.push_str("{\"op\":\"Values\",\"vars\":");
            push_var_array(out, vars);
        }
        PhysicalOp::Leapfrog {
            atoms,
            var_order,
            graph,
        } => {
            let _ = write!(
                out,
                "{{\"op\":\"Leapfrog\",\"atoms\":{},\"vars\":",
                atoms.len()
            );
            push_var_array(out, var_order);
            let _ = write!(out, ",\"graph\":{}", graph_name_json(graph));
        }
        PhysicalOp::PathScan {
            subject,
            object,
            graph,
            ..
        } => {
            let _ = write!(
                out,
                "{{\"op\":\"PathScan\",\"s\":{},\"o\":{},\"graph\":{}",
                term_pat_json(subject),
                term_pat_json(object),
                graph_name_json(graph)
            );
        }
        PhysicalOp::GraphNames { graph } => {
            let _ = write!(
                out,
                "{{\"op\":\"GraphNames\",\"graph\":{}",
                graph_name_json(graph)
            );
        }
        PhysicalOp::Empty => out.push_str("{\"op\":\"Empty\""),
        _ => unreachable!("non-leaf in emit_leaf"),
    }
}

pub fn render_op_json(
    op: &PhysicalOp,
    costs: Option<&PlanCostTable>,
    stats: Option<&[NodeAnalyzeStats]>,
) -> String {
    let mut out = String::with_capacity(256);
    let mut work: Vec<JsonStep<'_>> = vec![JsonStep::Down(op)];
    let mut next_id = 0usize;

    while let Some(step) = work.pop() {
        match step {
            JsonStep::Lit(s) => out.push_str(s),
            JsonStep::Owned(s) => out.push_str(&s),
            JsonStep::EndObj(id) => {
                append_node_annotations(&mut out, id, costs, stats);
                out.push('}');
            }
            JsonStep::Down(cur) => {
                let id = next_id;
                next_id += 1;
                match cur {
                    PhysicalOp::PprPipe {
                        input,
                        node_var,
                        seed_var,
                        damping,
                        preds,
                        graph,
                    } => {
                        let mut tail = format!(",\"node\":\"?{node_var}\",\"seed_var\":\"?{seed_var}\",\"damping\":{damping},\"preds\":");
                        push_opt_str_list(&mut tail, preds);
                        let _ = write!(tail, ",\"graph\":{}", graph_name_json(graph));
                        push_unary(
                            &mut work,
                            &mut out,
                            id,
                            "{\"op\":\"PprPipe\",\"input\":",
                            input,
                            Some(tail),
                        );
                    }
                    PhysicalOp::ScorePipe {
                        input,
                        node_var,
                        model,
                        graph,
                    } => {
                        let tail = format!(
                            ",\"node\":\"?{node_var}\",\"model\":\"{}\",\"graph\":{}",
                            json_escape_str(model),
                            graph_name_json(graph)
                        );
                        push_unary(
                            &mut work,
                            &mut out,
                            id,
                            "{\"op\":\"ScorePipe\",\"input\":",
                            input,
                            Some(tail),
                        );
                    }
                    PhysicalOp::Filter { input, graph, .. } => {
                        let tail = format!(",\"graph\":{}", graph_name_json(graph));
                        push_unary(
                            &mut work,
                            &mut out,
                            id,
                            "{\"op\":\"Filter\",\"input\":",
                            input,
                            Some(tail),
                        );
                    }
                    PhysicalOp::Extend {
                        input, var, graph, ..
                    } => {
                        let pre = format!("{{\"op\":\"Extend\",\"var\":\"?{}\",\"input\":", var.0);
                        let tail = format!(",\"graph\":{}", graph_name_json(graph));
                        push_unary(&mut work, &mut out, id, &pre, input, Some(tail));
                    }
                    PhysicalOp::Group {
                        input, group_vars, ..
                    } => {
                        let mut pre = String::from("{\"op\":\"Group\",\"group_vars\":");
                        push_var_array(&mut pre, group_vars);
                        pre.push_str(",\"input\":");
                        push_unary(&mut work, &mut out, id, &pre, input, None);
                    }
                    PhysicalOp::Project { input, projection } => {
                        let mut pre = String::from("{\"op\":\"Project\",\"projection\":");
                        push_var_array(&mut pre, projection);
                        pre.push_str(",\"input\":");
                        push_unary(&mut work, &mut out, id, &pre, input, None);
                    }
                    PhysicalOp::Distinct(inner) => push_unary(
                        &mut work,
                        &mut out,
                        id,
                        "{\"op\":\"Distinct\",\"input\":",
                        inner,
                        None,
                    ),
                    PhysicalOp::Reduced(inner) => push_unary(
                        &mut work,
                        &mut out,
                        id,
                        "{\"op\":\"Reduced\",\"input\":",
                        inner,
                        None,
                    ),
                    PhysicalOp::OrderBy { input, .. } => push_unary(
                        &mut work,
                        &mut out,
                        id,
                        "{\"op\":\"OrderBy\",\"input\":",
                        input,
                        None,
                    ),
                    PhysicalOp::Slice {
                        input,
                        start,
                        length,
                    } => {
                        let len_s = length.map_or_else(|| "null".to_string(), |n| n.to_string());
                        let pre = format!(
                            "{{\"op\":\"Slice\",\"start\":{start},\"length\":{len_s},\"input\":"
                        );
                        push_unary(&mut work, &mut out, id, &pre, input, None);
                    }
                    PhysicalOp::Service {
                        endpoint, inner, ..
                    } => {
                        let ep = match endpoint {
                            TermPat::Iri(i) => i.clone(),
                            TermPat::Var(v) => format!("?{v}"),
                            other => format!("{other:?}"),
                        };
                        let pre = format!(
                            "{{\"op\":\"Service\",\"endpoint\":\"{}\",\"input\":",
                            json_escape_str(&ep)
                        );
                        push_unary(&mut work, &mut out, id, &pre, inner, None);
                    }
                    PhysicalOp::BackfillGraphVar { input, var, .. } => {
                        let pre = format!(
                            "{{\"op\":\"BackfillGraphVar\",\"var\":\"?{}\",\"input\":",
                            var.0
                        );
                        push_unary(&mut work, &mut out, id, &pre, input, None);
                    }
                    PhysicalOp::ForEachGraph { graph, inner } => {
                        let pre = format!(
                            "{{\"op\":\"ForEachGraph\",\"graph\":{},\"input\":",
                            graph_name_json(graph)
                        );
                        push_unary(&mut work, &mut out, id, &pre, inner, None);
                    }
                    PhysicalOp::Join {
                        left,
                        right,
                        algorithm,
                    } => {
                        let tail = format!(
                            ",\"algorithm\":\"{}\"",
                            json_escape_str(&format!("{algorithm:?}"))
                        );
                        push_binary(&mut work, &mut out, id, "Join", left, right, Some(tail));
                    }
                    PhysicalOp::LeftJoin {
                        left, right, graph, ..
                    } => {
                        push_binary(
                            &mut work,
                            &mut out,
                            id,
                            "LeftJoin",
                            left,
                            right,
                            Some(format!(",\"graph\":{}", graph_name_json(graph))),
                        );
                    }
                    PhysicalOp::Union(l, r) => {
                        push_binary(&mut work, &mut out, id, "Union", l, r, None)
                    }
                    PhysicalOp::Minus { left, right, graph } => {
                        push_binary(
                            &mut work,
                            &mut out,
                            id,
                            "Minus",
                            left,
                            right,
                            Some(format!(",\"graph\":{}", graph_name_json(graph))),
                        );
                    }
                    PhysicalOp::SemiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        out.push_str("{\"op\":\"SemiJoin\",\"keys\":");
                        push_var_array(&mut out, keys);
                        out.push_str(",\"left\":");
                        work.push(JsonStep::EndObj(id));
                        work.push(JsonStep::Owned(format!(
                            ",\"graph\":{}",
                            graph_name_json(graph)
                        )));
                        work.push(JsonStep::Down(right));
                        work.push(JsonStep::Lit(",\"right\":"));
                        work.push(JsonStep::Down(left));
                    }
                    PhysicalOp::AntiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        out.push_str("{\"op\":\"AntiJoin\",\"keys\":");
                        push_var_array(&mut out, keys);
                        out.push_str(",\"left\":");
                        work.push(JsonStep::EndObj(id));
                        work.push(JsonStep::Owned(format!(
                            ",\"graph\":{}",
                            graph_name_json(graph)
                        )));
                        work.push(JsonStep::Down(right));
                        work.push(JsonStep::Lit(",\"right\":"));
                        work.push(JsonStep::Down(left));
                    }
                    leaf => {
                        emit_leaf(&mut out, leaf);
                        append_node_annotations(&mut out, id, costs, stats);
                        out.push('}');
                    }
                }
            }
        }
    }
    out
}

pub fn op_to_json(op: &PhysicalOp) -> String {
    render_op_json(op, None, None)
}

pub fn op_to_json_with_costs(op: &PhysicalOp, costs: &PlanCostTable) -> String {
    render_op_json(op, Some(costs), None)
}

pub fn render_explain_analyze(
    op: &PhysicalOp,
    costs: &PlanCostTable,
    collector: &AnalyzeCollector,
    total_exec_ns: u64,
    score_calls_json: &str,
) -> String {
    let stats = collector.snapshot();
    let plan_json = render_op_json(op, Some(costs), Some(&stats));
    let sum = collector.summarize(&stats, costs, total_exec_ns);
    format!(
        "{{\"plan\":{plan_json},\"score_calls\":[{score_calls_json}],\"summary\":{{\"node_count\":{},\"total_rows_out\":{},\"total_exec_ms\":{:.3},\"hot_node_id\":{},\"slowest_node_id\":{},\"max_est_actual_ratio\":{:.2}}}}}",
        sum.node_count,
        sum.total_rows_out,
        sum.total_exec_ms,
        sum.hot_node_id,
        sum.slowest_node_id,
        sum.max_est_actual_ratio
    )
}
