//! 优化器 v1 启发式管线（ADR-D5；深查 08 §10.3）
//!
//! 三 pass 管线：normalize（空 BGP 消除）→ reorder（BGP 贪心重排，权重表 +
//! rdf:type 特案）→ push_filters（FILTER 下推，v1 简化）。pass 间 Algebra 树
//! 转换，不引入代价模型（v2）。~~优化器不路由 WCOJ~~——**批 CE-A1 起环形
//! BGP 在 AGM×4 严格优于二元估计时路由 LFTJ**（`ring` 模块 + 物理计划期
//! 改写，P2 #17 移门回拉；ADR-D7 占位 LeapfrogTriejoin 兑现为
//! `PhysicalOp::Leapfrog` 真执行器）。

use crate::algebra::GraphPattern;

pub mod cbo;
pub mod estimate;
pub mod in_constants;
pub mod normalize;
pub mod push_filters;
pub mod reorder;
pub(crate) mod rewrite;
// 批 CE-A1（P2 #17）：环形 BGP 识别（GYO）+ AGM×4 路由判定
pub mod ring;

pub use estimate::{estimate, estimate_in};
pub use estimate::{
    heuristic::HeuristicEstimator, stats::MemStatsProvider, BindingContext, CardinalityEstimator,
    Estimate, StatisticsProvider,
};

/// 优化器：estimator 为 None 时 reorder 退化纯启发式权重表（无统计场景兜底）
pub struct Optimizer {
    pub estimator: Option<Box<dyn CardinalityEstimator>>,
}

impl Optimizer {
    /// 四 pass 管线：normalize → in 常量注入 → reorder → push_filters
    /// 批 BL（ADR-BL2）：注入先于 reorder——模式 o 位常量化后重排与
    /// GOSP 点查路由自然生效
    pub fn optimize(&self, pattern: GraphPattern) -> GraphPattern {
        self.optimize_in(pattern, &crate::algebra::GraphName::Default)
    }

    /// 指定默认图统计上下文的优化入口（单 FROM <G> 时使用 DefaultSource(G) 获取精确分桶统计）
    pub fn optimize_in(
        &self,
        pattern: GraphPattern,
        graph: &crate::algebra::GraphName,
    ) -> GraphPattern {
        self.optimize_in_with_opts(pattern, graph, true)
    }

    /// `#146`: 可显式透传 `allow_wcoj` 的统一优化入口（`execute` / `explain` 同源使用 `!cfg.disable_wcoj`）。
    pub fn optimize_in_with_opts(
        &self,
        pattern: GraphPattern,
        graph: &crate::algebra::GraphName,
        allow_wcoj: bool,
    ) -> GraphPattern {
        let p = normalize::run(pattern);
        let p = rewrite::run(p, graph);
        let p = in_constants::run(p);
        let p = reorder::run_in_with_opts(&p, self.estimator.as_deref(), graph, allow_wcoj);
        push_filters::run(p)
    }
}
