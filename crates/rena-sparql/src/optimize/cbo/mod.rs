//! Issue `#146`：SPARQL 统一代价优化器（CBO）核心入口与公共数据结构。

pub mod cardinality;
pub mod cost;
pub mod dp;
pub mod dp_greedy;
mod dp_state;
pub mod join_card;
pub mod join_graph;
mod physical_cost;
pub mod physical_select;
#[cfg(test)]
mod tests;

use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, Variable};
use crate::optimize::cbo::join_graph::{extract_cluster, ClusterLeaf, JoinCluster};
use crate::optimize::estimate::{CardinalityEstimator, StatisticsProvider};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NodeCost {
    pub est_rows: f64,
    pub startup_cost: f64,
    pub total_cost: f64,
    pub io_cost: f64,
    pub cpu_cost: f64,
    pub mem_cost: f64,
}

impl NodeCost {
    #[inline]
    pub fn new(
        est_rows: f64,
        startup_cost: f64,
        io_cost: f64,
        cpu_cost: f64,
        mem_cost: f64,
    ) -> Self {
        let total = (io_cost + cpu_cost + mem_cost).max(startup_cost);
        Self {
            est_rows: est_rows.max(0.0),
            startup_cost: startup_cost.max(0.0),
            total_cost: total.max(0.0),
            io_cost: io_cost.max(0.0),
            cpu_cost: cpu_cost.max(0.0),
            mem_cost: mem_cost.max(0.0),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlanCostTable {
    pub costs: Vec<NodeCost>,
}

impl PlanCostTable {
    #[inline]
    pub fn get(&self, node_id: usize) -> Option<NodeCost> {
        self.costs.get(node_id).copied()
    }

    #[inline]
    pub fn root_cost(&self) -> Option<NodeCost> {
        self.costs.first().copied()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CostWeights {
    pub seq_page_io: f64,
    pub rand_probe_io: f64,
    pub cpu_tuple: f64,
    pub cpu_hash_build: f64,
    pub cpu_hash_probe: f64,
    pub mem_row_penalty: f64,
    pub mem_large_build_threshold: f64,
    pub mem_large_build_factor: f64,
    pub cross_join_penalty: f64,
    pub wcoj_seek_cost: f64,
}

impl Default for CostWeights {
    fn default() -> Self {
        Self {
            seq_page_io: 0.25,
            rand_probe_io: 2.2,
            cpu_tuple: 0.05,
            cpu_hash_build: 0.18,
            cpu_hash_probe: 0.09,
            mem_row_penalty: 0.02,
            mem_large_build_threshold: 65_536.0,
            mem_large_build_factor: 2.5,
            cross_join_penalty: 120.0,
            wcoj_seek_cost: 2.0,
        }
    }
}

pub struct CboContext<'a> {
    pub stats: Option<&'a dyn StatisticsProvider>,
    pub est: Option<&'a dyn CardinalityEstimator>,
    pub graph: &'a GraphName,
    pub weights: CostWeights,
    pub allow_wcoj: bool,
    pub limit_hint: Option<usize>,
}

fn is_terminal_opaque(p: &GraphPattern) -> bool {
    matches!(
        p,
        GraphPattern::Path { .. }
            | GraphPattern::Values { .. }
            | GraphPattern::Service { .. }
            | GraphPattern::Empty
    )
}

enum UnaryTag {
    Extend {
        var: Variable,
        expr: Expr,
    },
    Slice {
        start: usize,
        length: Option<usize>,
    },
    OrderBy(Vec<(Expr, bool)>),
    Project(Vec<Variable>),
    Distinct,
    Reduced,
    Graph(GraphName),
    Group {
        group_vars: Vec<Variable>,
        aggregations: Vec<(Variable, AggExpr)>,
    },
    Subquery(Vec<Variable>),
}

enum BinaryTag {
    Union,
    LeftJoin(Option<Expr>),
    Minus,
    SemiJoin { anti: bool },
}

enum ClusterWork {
    Down(GraphPattern, GraphName, HashSet<Variable>, Option<usize>),
    FinishCluster {
        cluster: JoinCluster,
        opaque_positions: Vec<usize>,
        graph: GraphName,
        limit_hint: Option<usize>,
    },
    RebuildUnary(UnaryTag),
    RebuildBinaryLeft {
        tag: BinaryTag,
        right: GraphPattern,
        graph: GraphName,
        bound: HashSet<Variable>,
        limit_hint: Option<usize>,
    },
    RebuildBinaryRight(BinaryTag),
}

#[allow(clippy::too_many_arguments)]
fn push_down_cluster_node(
    node: GraphPattern,
    graph: GraphName,
    bound: HashSet<Variable>,
    limit_hint: Option<usize>,
    stats: Option<&dyn StatisticsProvider>,
    est: Option<&dyn CardinalityEstimator>,
    allow_wcoj: bool,
    work: &mut Vec<ClusterWork>,
    out: &mut Vec<GraphPattern>,
) {
    match node {
        GraphPattern::Bgp(_) | GraphPattern::Join(_, _) | GraphPattern::Filter { .. } => {
            let mut cluster = extract_cluster(&node, &graph, &bound);
            let mut opaque_positions = Vec::new();
            let mut opaque_subs = Vec::new();
            for (idx, leaf) in cluster.leaves.iter_mut().enumerate() {
                if let ClusterLeaf::Opaque(gp) = leaf {
                    if !is_terminal_opaque(gp) {
                        let taken = std::mem::replace(gp, GraphPattern::Empty);
                        opaque_positions.push(idx);
                        opaque_subs.push(taken);
                    }
                }
            }
            if opaque_subs.is_empty() {
                let ctx = CboContext {
                    stats,
                    est,
                    graph: &graph,
                    weights: CostWeights::default(),
                    allow_wcoj,
                    limit_hint,
                };
                out.push(dp::optimize_cluster(cluster, &ctx));
            } else {
                work.push(ClusterWork::FinishCluster {
                    cluster,
                    opaque_positions,
                    graph: graph.clone(),
                    limit_hint,
                });
                for sub in opaque_subs.into_iter().rev() {
                    work.push(ClusterWork::Down(sub, graph.clone(), bound.clone(), None));
                }
            }
        }
        GraphPattern::Extend { inner, var, expr } => {
            work.push(ClusterWork::RebuildUnary(UnaryTag::Extend { var, expr }));
            work.push(ClusterWork::Down(*inner, graph, bound, limit_hint));
        }
        GraphPattern::Slice {
            inner,
            start,
            length,
        } => {
            let next_lim = length.map(|l| start.saturating_add(l));
            work.push(ClusterWork::RebuildUnary(UnaryTag::Slice { start, length }));
            work.push(ClusterWork::Down(*inner, graph, bound, next_lim));
        }
        GraphPattern::OrderBy { inner, conditions } => {
            work.push(ClusterWork::RebuildUnary(UnaryTag::OrderBy(conditions)));
            work.push(ClusterWork::Down(*inner, graph, bound, None));
        }
        GraphPattern::Project { inner, projection } => {
            work.push(ClusterWork::RebuildUnary(UnaryTag::Project(projection)));
            work.push(ClusterWork::Down(*inner, graph, bound, limit_hint));
        }
        GraphPattern::Distinct(inner) => {
            work.push(ClusterWork::RebuildUnary(UnaryTag::Distinct));
            work.push(ClusterWork::Down(*inner, graph, bound, None));
        }
        GraphPattern::Reduced(inner) => {
            work.push(ClusterWork::RebuildUnary(UnaryTag::Reduced));
            work.push(ClusterWork::Down(*inner, graph, bound, limit_hint));
        }
        GraphPattern::Graph { graph: g, inner } => match &g {
            GraphName::Named(_) | GraphName::DefaultSource(_) => {
                let g2 = g.clone();
                work.push(ClusterWork::RebuildUnary(UnaryTag::Graph(g)));
                work.push(ClusterWork::Down(*inner, g2, bound, limit_hint));
            }
            _ => out.push(GraphPattern::Graph { graph: g, inner }),
        },
        GraphPattern::Group {
            inner,
            group_vars,
            aggregations,
        } => {
            work.push(ClusterWork::RebuildUnary(UnaryTag::Group {
                group_vars,
                aggregations,
            }));
            work.push(ClusterWork::Down(*inner, graph, HashSet::new(), None));
        }
        GraphPattern::Subquery {
            algebra,
            projection,
        } => {
            work.push(ClusterWork::RebuildUnary(UnaryTag::Subquery(projection)));
            work.push(ClusterWork::Down(*algebra, graph, HashSet::new(), None));
        }
        GraphPattern::Union(l, r) => push_binary_step(
            BinaryTag::Union,
            *l,
            *r,
            graph,
            bound.clone(),
            bound,
            limit_hint,
            work,
        ),
        GraphPattern::LeftJoin { left, right, expr } => push_binary_step(
            BinaryTag::LeftJoin(expr),
            *left,
            *right,
            graph,
            bound,
            HashSet::new(),
            limit_hint,
            work,
        ),
        GraphPattern::Minus(l, r) => push_binary_step(
            BinaryTag::Minus,
            *l,
            *r,
            graph,
            bound,
            HashSet::new(),
            limit_hint,
            work,
        ),
        GraphPattern::SemiJoin { left, right } => push_binary_step(
            BinaryTag::SemiJoin { anti: false },
            *left,
            *right,
            graph,
            bound.clone(),
            bound,
            limit_hint,
            work,
        ),
        GraphPattern::AntiJoin { left, right } => push_binary_step(
            BinaryTag::SemiJoin { anti: true },
            *left,
            *right,
            graph,
            bound.clone(),
            bound,
            limit_hint,
            work,
        ),
        terminal => out.push(terminal),
    }
}

#[allow(clippy::too_many_arguments)]
fn push_binary_step(
    tag: BinaryTag,
    left: GraphPattern,
    right: GraphPattern,
    graph: GraphName,
    left_bound: HashSet<Variable>,
    right_bound: HashSet<Variable>,
    limit_hint: Option<usize>,
    work: &mut Vec<ClusterWork>,
) {
    work.push(ClusterWork::RebuildBinaryLeft {
        tag,
        right,
        graph: graph.clone(),
        bound: right_bound,
        limit_hint,
    });
    work.push(ClusterWork::Down(left, graph, left_bound, limit_hint));
}

fn rebuild_unary_tag(tag: UnaryTag, inner: GraphPattern) -> GraphPattern {
    match tag {
        UnaryTag::Extend { var, expr } => GraphPattern::Extend {
            inner: Box::new(inner),
            var,
            expr,
        },
        UnaryTag::Slice { start, length } => GraphPattern::Slice {
            inner: Box::new(inner),
            start,
            length,
        },
        UnaryTag::OrderBy(conditions) => GraphPattern::OrderBy {
            inner: Box::new(inner),
            conditions,
        },
        UnaryTag::Project(projection) => GraphPattern::Project {
            inner: Box::new(inner),
            projection,
        },
        UnaryTag::Distinct => GraphPattern::Distinct(Box::new(inner)),
        UnaryTag::Reduced => GraphPattern::Reduced(Box::new(inner)),
        UnaryTag::Graph(graph) => GraphPattern::Graph {
            graph,
            inner: Box::new(inner),
        },
        UnaryTag::Group {
            group_vars,
            aggregations,
        } => GraphPattern::Group {
            inner: Box::new(inner),
            group_vars,
            aggregations,
        },
        UnaryTag::Subquery(projection) => GraphPattern::Subquery {
            algebra: Box::new(inner),
            projection,
        },
    }
}

fn rebuild_binary_tag(tag: BinaryTag, left: GraphPattern, right: GraphPattern) -> GraphPattern {
    match tag {
        BinaryTag::Union => GraphPattern::Union(Box::new(left), Box::new(right)),
        BinaryTag::LeftJoin(expr) => GraphPattern::LeftJoin {
            left: Box::new(left),
            right: Box::new(right),
            expr,
        },
        BinaryTag::Minus => GraphPattern::Minus(Box::new(left), Box::new(right)),
        BinaryTag::SemiJoin { anti: false } => GraphPattern::SemiJoin {
            left: Box::new(left),
            right: Box::new(right),
        },
        BinaryTag::SemiJoin { anti: true } => GraphPattern::AntiJoin {
            left: Box::new(left),
            right: Box::new(right),
        },
    }
}

/// 全代数树全迭代显式工作栈 CBO 入口：零 Rust 调用栈递归，免疫 10,000 层深链溢栈。
pub fn optimize_join_clusters(
    root: &GraphPattern,
    est: Option<&dyn CardinalityEstimator>,
    root_graph: &GraphName,
    allow_wcoj: bool,
) -> GraphPattern {
    let stats = est.and_then(|e| e.stats_provider());
    let mut work = vec![ClusterWork::Down(
        root.clone(),
        root_graph.clone(),
        HashSet::new(),
        None,
    )];
    let mut out: Vec<GraphPattern> = Vec::new();

    while let Some(step) = work.pop() {
        match step {
            ClusterWork::Down(node, graph, bound, limit_hint) => push_down_cluster_node(
                node, graph, bound, limit_hint, stats, est, allow_wcoj, &mut work, &mut out,
            ),

            ClusterWork::FinishCluster {
                mut cluster,
                opaque_positions,
                graph,
                limit_hint,
            } => {
                let start_idx = out.len() - opaque_positions.len();
                let resolved: Vec<_> = out.drain(start_idx..).collect();
                for (pos, opt_gp) in opaque_positions.into_iter().zip(resolved) {
                    cluster.leaves[pos] = ClusterLeaf::Opaque(opt_gp);
                }
                let ctx = CboContext {
                    stats,
                    est,
                    graph: &graph,
                    weights: CostWeights::default(),
                    allow_wcoj,
                    limit_hint,
                };
                out.push(dp::optimize_cluster(cluster, &ctx));
            }
            ClusterWork::RebuildUnary(tag) => {
                let inner = out.pop().expect("cbo unary inner");
                out.push(rebuild_unary_tag(tag, inner));
            }
            ClusterWork::RebuildBinaryLeft {
                tag,
                right,
                graph,
                mut bound,
                limit_hint,
            } => {
                if matches!(tag, BinaryTag::SemiJoin { .. }) {
                    if let Some(left_res) = out.last() {
                        bound.extend(crate::optimize::reorder::pattern_guaranteed_bound_vars(
                            left_res,
                        ));
                    }
                }
                work.push(ClusterWork::RebuildBinaryRight(tag));
                work.push(ClusterWork::Down(right, graph, bound, limit_hint));
            }
            ClusterWork::RebuildBinaryRight(tag) => {
                let right = out.pop().expect("cbo binary right");
                let left = out.pop().expect("cbo binary left");
                out.push(rebuild_binary_tag(tag, left, right));
            }
        }
    }
    out.pop().expect("cbo root result")
}
