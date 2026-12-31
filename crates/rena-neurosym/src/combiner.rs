//! 批 AY（模式 A 候选流 PoC，ADR-AY1）：t-norm 分数组合器——深查 06 §3.2
//! CQD（Compound Query Decomposition）的 ScoreCombiner 组件。
//!
//! 模式 A 语义 =「符号侧推出候选流 + 神经侧打分 + t-norm 聚合」：多变量
//! 查询的逐变量分数经 t-norm 合成合取分（CQD beam search 的核心算子）。
//! PoC 定位：**库面语义验证**（组合数学 + 契约）——非叶物理算子接线
//! （NeuralScoreOp 消费输入流）的改动面评估见台账，实装归 v3 立项裁决。
//!
//! t-norm 三种（深查 §3.2 表）：
//! - Product：a·b（CQD 默认——可微性好，梯度可传）；
//! - Min：min(a,b)（Gödel——保守下界）；
//! - Łukasiewicz：max(0, a+b-1)（严格——快速归零）。
//!
//! 全部满足 t-norm 公理（交换/结合/单调/1 为幺元）——合取聚合的数学基础。

/// t-norm 合取组合器（批 AY ADR-AY1——CQD ScoreCombiner）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScoreCombiner {
    /// 乘积 t-norm：a·b（CQD 默认）
    #[default]
    Product,
    /// 最小 t-norm：min(a, b)（Gödel——保守）
    Min,
    /// Łukasiewicz t-norm：max(0, a+b-1)（严格）
    Lukasiewicz,
}

impl ScoreCombiner {
    /// 合取聚合（两分 → 合成分）。输入假定已过 [0,1] 钳制（ScoreSession
    /// 包装层契约）；防御性 min/max 钳制输出域。
    pub fn conjunct(&self, a: f64, b: f64) -> f64 {
        let (a, b) = (a.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
        match self {
            ScoreCombiner::Product => (a * b).clamp(0.0, 1.0),
            ScoreCombiner::Min => a.min(b),
            ScoreCombiner::Lukasiewicz => (a + b - 1.0).max(0.0),
        }
    }

    /// 折叠聚合（多分序列 → 合成分；空序列 = 1.0——t-norm 幺元）
    pub fn fold(&self, scores: &[f64]) -> f64 {
        scores
            .iter()
            .copied()
            .fold(1.0, |acc, s| self.conjunct(acc, s))
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            ScoreCombiner::Product => "product",
            ScoreCombiner::Min => "min",
            ScoreCombiner::Lukasiewicz => "lukasiewicz",
        }
    }
}

/// 候选预算（深查 §10.2.1 ScoreBudget——beam 截断策略 PoC 面）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreBudget {
    /// 候选上限（超限截断——truncate 策略）
    pub max_candidates: usize,
}

impl Default for ScoreBudget {
    fn default() -> Self {
        Self {
            max_candidates: 1000,
        }
    }
}

/// 按（已合成的）分数降序截断候选（beam 语义：保 top-k）。
/// 返回 (保留索引〔降序〕, truncated 标记)。
pub fn truncate_by_score(scores: &[f64], budget: &ScoreBudget) -> (Vec<usize>, bool) {
    if scores.len() <= budget.max_candidates {
        let mut idx: Vec<usize> = (0..scores.len()).collect();
        idx.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
        return (idx, false);
    }
    let mut idx: Vec<usize> = (0..scores.len()).collect();
    idx.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
    idx.truncate(budget.max_candidates);
    (idx, true)
}
