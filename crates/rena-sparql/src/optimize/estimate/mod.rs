//! 基数估计器 + 统计提供者（ADR-D6；深查 08 §10.2/§6.3.1）
//!
//! `StatisticsProvider` 是可选扩展 trait（红线 4：不进 Dataset 主 trait），
//! v1 无统计实现——`HeuristicEstimator` 持 `Option<Box<dyn StatisticsProvider>>`，
//! None 时退化启发式权重表（`heuristic` 模块）。

use crate::algebra::{TriplePattern, Variable};
use rena_rdf::term::NamedNode;
use std::collections::HashSet;

pub mod heuristic;
pub mod stats;

pub use heuristic::{estimate, estimate_in, HeuristicEstimator};
pub use stats::MemStatsProvider;

/// 统计提供者（可选扩展 trait，能力探测模式同批 B ADR-B2；v2 离线统计子系统落地）
pub trait StatisticsProvider: Send + Sync {
    /// 谓语三元组总数（无统计返回 None）
    fn predicate_total(&self, p: &NamedNode) -> Option<u64>;
    /// 谓语不同主语数
    fn predicate_distinct_subject(&self, p: &NamedNode) -> Option<u64>;
    /// 谓语不同宾语数
    fn predicate_distinct_object(&self, p: &NamedNode) -> Option<u64>;
    /// 谓语对共现数（同主语连接对）
    fn pair_count(&self, p1: &NamedNode, p2: &NamedNode) -> Option<u64>;
    /// 统计世代号（漂移重算判定用）
    fn epoch(&self) -> u64;
    /// 批 BC（ADR-BC1）：命名图内谓语三元组总数（默认 None = 无命名图
    /// 统计——调用方回退默认图值〔union 语义近似〕；MemStatsProvider 分桶实现）
    fn predicate_total_in(&self, _p: &NamedNode, _g: &NamedNode) -> Option<u64> {
        None
    }
    /// 批 BC（ADR-BC1）：命名图内谓语不同主语数（默认 None 同上）
    fn predicate_distinct_subject_in(&self, _p: &NamedNode, _g: &NamedNode) -> Option<u64> {
        None
    }
    /// 批 BC（ADR-BC1）：命名图内谓语不同宾语数（默认 None 同上）
    fn predicate_distinct_object_in(&self, _p: &NamedNode, _g: &NamedNode) -> Option<u64> {
        None
    }
    /// 批 BE（ADR-BE2）：命名图内谓语对共现数（默认 None——MemStatsProvider
    /// 命名图分桶兑现；同主语对 + 同宾语对合并计数）
    fn predicate_pair_in(&self, _p1: &NamedNode, _p2: &NamedNode, _g: &NamedNode) -> Option<u64> {
        None
    }
    /// 批 BF（ADR-BF2）：全部已知谓语（默认空 = 提供者无变量谓语统计面，
    /// 调用方回退权重表；MemStatsProvider 兑现返回默认图 total 键集——
    /// 变量谓语估计枚举源）
    fn all_predicates(&self) -> Vec<NamedNode> {
        Vec::new()
    }
    /// #143：命名图内全部已知谓语（默认空 = 调用方按需回退 `all_predicates`；
    /// `MemStatsProvider` 按命名图分桶兑现）
    fn all_predicates_in(&self, _g: &NamedNode) -> Vec<NamedNode> {
        Vec::new()
    }
    /// `#146`：获取默认图或命名图内某谓语的宾语 Top-K MCV 摘要（默认 `None` 保向后兼容）
    fn predicate_object_mcv_in(
        &self,
        _p: &NamedNode,
        _g: Option<&NamedNode>,
    ) -> Option<&[rena_storage::ObjectMcvEntry]> {
        None
    }
    /// `#146`：获取默认图或命名图内某谓语的 `0xB..=0xE` 内联直方图摘要（默认 `None` 保向后兼容）
    fn predicate_inline_histograms_in(
        &self,
        _p: &NamedNode,
        _g: Option<&NamedNode>,
    ) -> Option<&[rena_storage::InlineRangeHistogram]> {
        None
    }
    /// `#146`：计算给定 `tag` 与闭区间 `[lo, hi]` 在目标谓语分布中的命中比例（默认 `None`）
    fn predicate_inline_range_fraction_in(
        &self,
        p: &NamedNode,
        g: Option<&NamedNode>,
        tag: u8,
        lo: u64,
        hi: u64,
    ) -> Option<f64> {
        let hists = self.predicate_inline_histograms_in(p, g)?;
        let hist = hists.iter().find(|h| h.tag == tag)?;
        Some(hist.estimate_range_fraction(lo, hi))
    }
}

/// 基数估计器（优化器 reorder pass 的唯一代价来源；v2 接代价模型）
pub trait CardinalityEstimator: Send + Sync {
    /// 单模式估计（bound 为贪心重排中已选定模式绑定的变量集；graph 为
    /// BGP 图上下文——批 BC ADR-BC1：命名图统计分桶键）
    fn estimate_pattern(
        &self,
        pat: &TriplePattern,
        bound: &BindingContext,
        graph: &crate::algebra::GraphName,
    ) -> Estimate;
    /// join 结果估计（keys 为左右共享变量；graph = BGP 图上下文——批 BE
    /// ADR-BE2：命名图 pair 分桶消费通道）
    fn estimate_join(
        &self,
        left: &Estimate,
        right: &Estimate,
        keys: &[Variable],
        graph: &crate::algebra::GraphName,
    ) -> Estimate;
    /// `#146`：可选暴露底层统计提供者（默认 `None`，`HeuristicEstimator` 覆盖返回）
    fn stats_provider(&self) -> Option<&dyn StatisticsProvider> {
        None
    }
}

/// 绑定上下文：贪心重排中先选模式已绑定的变量集
#[derive(Debug, Clone, Default)]
pub struct BindingContext {
    pub bound_vars: HashSet<Variable>,
}

/// 估计结果：基数 + 各变量多重性 + 变量谓语归属（批 BD ADR-BD2——
/// estimate_join 共现收紧的消费键：模式自由变量 → 所在谓语）
#[derive(Debug, Clone)]
pub struct Estimate {
    pub cardinality: f64,
    pub multiplicities: Vec<(Variable, f64)>,
    /// 批 BD：变量 → 该模式所在谓语（estimate_join 查 pair_count 用）
    pub var_predicates: Vec<(Variable, NamedNode)>,
    /// 批 BF（ADR-BF1）：本贪心链已消费的谓语对（estimate_join pair 收紧
    /// 时记录；join 产物继承左右并集 + 新消费对——同一 (p1,p2) 只消费一次，
    /// 避免三模式链重复 min 收紧致基数虚低）
    pub consumed_pairs: Vec<(NamedNode, NamedNode)>,
}
