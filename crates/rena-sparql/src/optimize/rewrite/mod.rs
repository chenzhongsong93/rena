//! Issue `#145`: SPARQL 通用代数等价重写引擎（有界不动点调度入口）。
//!
//! - 全局预算硬上限：`MAX_REWRITE_ROUNDS = 8`、`MAX_REWRITE_NODES = 65_536`、`MAX_EXPAND_ROWS = 64`；
//! - 全调度及子 pass 均直接维护 `changed: bool`，**严禁**对 `GraphPattern` 调用递归 `PartialEq` 或 `Debug`；
//! - 跨轮共享单调递增 `cse_counter` / `sq_counter`，杜绝临时变量重名冲突。

pub(crate) mod analysis;
mod analysis_expr;
pub(crate) mod decorrelate;
mod decorrelate_exists;
mod decorrelate_values;
pub(crate) mod distinct_semi;
pub(crate) mod distribute;
mod distribute_values;
pub(crate) mod equiv_cse;
mod equiv_cse_passes;
#[cfg(test)]
mod tests;

use crate::algebra::{GraphName, GraphPattern};

pub(crate) const MAX_REWRITE_ROUNDS: usize = 8;
pub(crate) const MAX_REWRITE_NODES: usize = 65_536;
#[allow(dead_code)]
pub(crate) const MAX_EXPAND_ROWS: usize = 64;

/// 对代数查询树执行有界不动点通用等价重写。
pub(crate) fn run(root: GraphPattern, graph: &GraphName) -> GraphPattern {
    if analysis::node_count(&root) > MAX_REWRITE_NODES {
        return root;
    }
    let mut cur = root;
    let mut cse_counter = 0usize;
    let mut sq_counter = 0usize;

    for _round in 0..MAX_REWRITE_ROUNDS {
        let mut round_changed = false;

        let cur_nodes = analysis::node_count(&cur);
        if cur_nodes > MAX_REWRITE_NODES {
            break;
        }
        let budget = MAX_REWRITE_NODES - cur_nodes;

        let (next, c1) = equiv_cse::run(cur, graph, &mut cse_counter, budget);
        cur = next;
        round_changed |= c1;

        let cur_nodes = analysis::node_count(&cur);
        if cur_nodes > MAX_REWRITE_NODES {
            break;
        }
        let budget = MAX_REWRITE_NODES - cur_nodes;

        let (next, c2) = distribute::run(cur, graph, budget);
        cur = next;
        round_changed |= c2;

        let cur_nodes = analysis::node_count(&cur);
        if cur_nodes > MAX_REWRITE_NODES {
            break;
        }
        let budget = MAX_REWRITE_NODES - cur_nodes;

        let (next, c3) = decorrelate::run(cur, graph, &mut sq_counter, budget);
        cur = next;
        round_changed |= c3;

        let cur_nodes = analysis::node_count(&cur);
        if cur_nodes > MAX_REWRITE_NODES {
            break;
        }
        let budget = MAX_REWRITE_NODES - cur_nodes;

        let (next, c4) = distinct_semi::run(cur, graph, budget);
        cur = next;
        round_changed |= c4;

        if !round_changed {
            break;
        }
    }
    cur
}
