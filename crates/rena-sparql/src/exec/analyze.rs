//! Issue `#146`：物理计划前序拓扑索引与 `EXPLAIN ANALYZE` 运行期采样收集器。

use crate::exec::physical::{PhysicalOp, WallInstant};
use crate::optimize::cbo::{NodeCost, PlanCostTable};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub(crate) fn wall_elapsed_nanos(start: WallInstant) -> u64 {
    start.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

#[cfg(target_arch = "wasm32")]
#[inline]
pub(crate) fn wall_elapsed_nanos(_start: WallInstant) -> u64 {
    0
}

#[derive(Debug, Clone, Copy)]
pub struct PlanNodeMeta {
    pub parent: Option<usize>,
    pub arity: u8,
    pub left_child: usize,
    pub right_child: usize,
    pub subtree_size: usize,
}

#[derive(Debug, Clone)]
pub struct PlanTreeMeta {
    pub nodes: Vec<PlanNodeMeta>,
}

impl PlanTreeMeta {
    pub fn build(root: &PhysicalOp) -> Self {
        let mut nodes: Vec<PlanNodeMeta> = Vec::new();
        let mut stack: Vec<(Option<usize>, &PhysicalOp)> = vec![(None, root)];

        while let Some((parent, op)) = stack.pop() {
            let id = nodes.len();
            match op {
                PhysicalOp::IndexScan { .. }
                | PhysicalOp::IndexRangeScan { .. }
                | PhysicalOp::KnnScan { .. }
                | PhysicalOp::KnnAnnScan { .. }
                | PhysicalOp::PprScan { .. }
                | PhysicalOp::ScoreScan { .. }
                | PhysicalOp::BestCandidateScan { .. }
                | PhysicalOp::Values { .. }
                | PhysicalOp::PathScan { .. }
                | PhysicalOp::Leapfrog { .. }
                | PhysicalOp::GraphNames { .. }
                | PhysicalOp::Empty => {
                    nodes.push(PlanNodeMeta {
                        parent,
                        arity: 0,
                        left_child: usize::MAX,
                        right_child: usize::MAX,
                        subtree_size: 1,
                    });
                }
                PhysicalOp::Filter { input, .. }
                | PhysicalOp::Extend { input, .. }
                | PhysicalOp::PprPipe { input, .. }
                | PhysicalOp::ScorePipe { input, .. }
                | PhysicalOp::Group { input, .. }
                | PhysicalOp::Project { input, .. }
                | PhysicalOp::Distinct(input)
                | PhysicalOp::Reduced(input)
                | PhysicalOp::OrderBy { input, .. }
                | PhysicalOp::Slice { input, .. }
                | PhysicalOp::Service { inner: input, .. }
                | PhysicalOp::BackfillGraphVar { input, .. }
                | PhysicalOp::ForEachGraph { inner: input, .. } => {
                    nodes.push(PlanNodeMeta {
                        parent,
                        arity: 1,
                        left_child: id + 1,
                        right_child: usize::MAX,
                        subtree_size: 1,
                    });
                    stack.push((Some(id), input));
                }
                PhysicalOp::Join { left, right, .. }
                | PhysicalOp::LeftJoin { left, right, .. }
                | PhysicalOp::Union(left, right)
                | PhysicalOp::Minus { left, right, .. }
                | PhysicalOp::SemiJoin { left, right, .. }
                | PhysicalOp::AntiJoin { left, right, .. } => {
                    nodes.push(PlanNodeMeta {
                        parent,
                        arity: 2,
                        left_child: id + 1,
                        right_child: usize::MAX,
                        subtree_size: 1,
                    });
                    stack.push((Some(id), right));
                    stack.push((Some(id), left));
                }
            }
        }

        for id in (0..nodes.len()).rev() {
            match nodes[id].arity {
                1 => {
                    let left = nodes[id].left_child;
                    nodes[id].subtree_size += nodes[left].subtree_size;
                }
                2 => {
                    let left = nodes[id].left_child;
                    let l_size = nodes[left].subtree_size;
                    let right = left + l_size;
                    nodes[id].right_child = right;
                    nodes[id].subtree_size += l_size + nodes[right].subtree_size;
                }
                _ => {}
            }
        }

        Self { nodes }
    }

    #[inline]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    pub fn left_id(&self, id: usize) -> Option<usize> {
        let m = self.nodes.get(id)?;
        (m.arity >= 1).then_some(m.left_child)
    }

    #[inline]
    pub fn right_id(&self, id: usize) -> Option<usize> {
        let m = self.nodes.get(id)?;
        (m.arity == 2).then_some(m.right_child)
    }
}

#[derive(Debug, Default)]
struct NodeAnalyzeAtomics {
    actual_rows: AtomicU64,
    actual_loops: AtomicU64,
    actual_time_ns: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NodeAnalyzeStats {
    pub actual_rows: u64,
    pub actual_loops: u64,
    pub actual_time_ns: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AnalyzeSummary {
    pub node_count: usize,
    pub total_rows_out: u64,
    pub total_exec_ms: f64,
    pub hot_node_id: usize,
    pub slowest_node_id: usize,
    pub max_est_actual_ratio: f64,
}

#[derive(Debug)]
pub struct AnalyzeCollector {
    pub meta: PlanTreeMeta,
    slots: Vec<NodeAnalyzeAtomics>,
}

impl AnalyzeCollector {
    pub fn new(op: &PhysicalOp) -> Self {
        let meta = PlanTreeMeta::build(op);
        let mut slots = Vec::with_capacity(meta.node_count());
        for _ in 0..meta.node_count() {
            slots.push(NodeAnalyzeAtomics::default());
        }
        Self { meta, slots }
    }

    #[inline]
    pub fn record_open(&self, node_id: usize) {
        if let Some(s) = self.slots.get(node_id) {
            s.actual_loops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_row(&self, node_id: usize) {
        if let Some(s) = self.slots.get(node_id) {
            s.actual_rows.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_rows(&self, node_id: usize, count: u64) {
        if let Some(s) = self.slots.get(node_id) {
            s.actual_rows.fetch_add(count, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_time_ns(&self, node_id: usize, ns: u64) {
        if let Some(s) = self.slots.get(node_id) {
            s.actual_time_ns.fetch_add(ns, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_run(&self, node_id: usize, rows: u64, elapsed_ns: u64) {
        if let Some(s) = self.slots.get(node_id) {
            s.actual_loops.fetch_add(1, Ordering::Relaxed);
            s.actual_rows.fetch_add(rows, Ordering::Relaxed);
            s.actual_time_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> Vec<NodeAnalyzeStats> {
        self.slots
            .iter()
            .map(|s| NodeAnalyzeStats {
                actual_rows: s.actual_rows.load(Ordering::Relaxed),
                actual_loops: s.actual_loops.load(Ordering::Relaxed),
                actual_time_ns: s.actual_time_ns.load(Ordering::Relaxed),
            })
            .collect()
    }

    pub fn summarize(
        &self,
        stats: &[NodeAnalyzeStats],
        costs: &PlanCostTable,
        total_exec_ns: u64,
    ) -> AnalyzeSummary {
        let total_rows_out = stats.first().map_or(0, |s| s.actual_rows);
        let mut hot_node_id = 0usize;
        let mut hot_rows = 0u64;
        let mut slowest_node_id = 0usize;
        let mut max_self_ns = 0u64;
        let mut max_ratio = 1.0f64;

        for (id, st) in stats.iter().enumerate() {
            if st.actual_loops > 0 && st.actual_rows > hot_rows {
                hot_rows = st.actual_rows;
                hot_node_id = id;
            }
            let mut child_ns = 0u64;
            if let Some(lid) = self.meta.left_id(id) {
                child_ns = child_ns.saturating_add(stats.get(lid).map_or(0, |s| s.actual_time_ns));
            }
            if let Some(rid) = self.meta.right_id(id) {
                child_ns = child_ns.saturating_add(stats.get(rid).map_or(0, |s| s.actual_time_ns));
            }
            let self_ns = st.actual_time_ns.saturating_sub(child_ns);
            if self_ns > max_self_ns {
                max_self_ns = self_ns;
                slowest_node_id = id;
            }
            if st.actual_loops > 0 {
                let est = costs
                    .get(id)
                    .map_or(NodeCost::default().est_rows, |c| c.est_rows)
                    .max(1.0);
                let per_loop_act = (st.actual_rows as f64 / st.actual_loops.max(1) as f64).max(1.0);
                max_ratio = max_ratio.max((est / per_loop_act).max(per_loop_act / est));
            }
        }

        AnalyzeSummary {
            node_count: self.meta.node_count(),
            total_rows_out,
            total_exec_ms: total_exec_ns as f64 / 1_000_000.0,
            hot_node_id,
            slowest_node_id,
            max_est_actual_ratio: max_ratio,
        }
    }
}
