//! v1 启发式权重表（功能详细设计 §3.2.6；Jena ReorderFixed 对照）
//!
//! 权重越小越先执行。rdf:type 特案抄 Jena ReorderFixed L85-88：
//! (?x rdf:type TERM) 是此类 rdf:type 密集图的高选择度模式，权重 5 排前；
//! (?x rdf:type ?T) 低选择度，权重 50 靠后。

use super::{BindingContext, CardinalityEstimator, Estimate, StatisticsProvider};
use crate::algebra::{TriplePattern, Variable};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use rena_rdf::term::NamedNode;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// 批 AZ（ADR-AZ3）：rena:score 模式恒权重 200（> 全变量 ??? 的 100）——
/// join 序中排最后。真实基数语义：ScoreScan 输出 = 全图主语数 N（远大于
/// 常规模式估计），现状 `?PO` 权重 3 把 score 排前 = Join(ScoreScan, 兄弟)
/// 形态（全图打分在前）；权重 200 后兄弟先行、score 最右——join 链天然
/// 形成「候选流先行、打分殿后」（深查「符号先行」精神）。恒 200 不分绑定
/// 态：打分是昂贵操作（RTT 主导）恒殿后，绑定态细分归真实负载驱动。
/// knn/knn_ann/ppr 不治：输出 k 行（用户指定）/消费形态单算子，无 N 基数
/// 病态 + 避免动 SPQ-191~199 既有锁 join 序（同病不同治保守裁决，台账在册）
const RENA_SCORE_WEIGHT: u32 = 200;

/// v1 启发式估计器：stats 为 None 时纯权重表退化（ADR-D6 能力探测兜底）。
/// 批 BB（ADR-BB2）：stats 形态升 Arc（跨查询共享——fuseki AppState 统计
/// 缓存注入对齐；Box 形态无既有外部构造面——tests 均为 None 字面量）
pub struct HeuristicEstimator {
    pub stats: Option<std::sync::Arc<dyn StatisticsProvider + Send + Sync>>,
}

impl CardinalityEstimator for HeuristicEstimator {
    fn estimate_pattern(
        &self,
        pat: &TriplePattern,
        bound: &BindingContext,
        graph: &crate::algebra::GraphName,
    ) -> Estimate {
        estimate_in(
            pat,
            bound,
            graph,
            self.stats.as_deref().map(|s| s as &dyn StatisticsProvider),
        )
    }

    /// 批 BC（ADR-BC2）：选择度乘积——`l × r / max(dv_l(k), dv_r(k))` 逐共享键
    /// 取两侧 distinct 下界的 max（均匀假设），clamp 到 `[max(l, r), l × r]`
    ///（保守夹挤：不劣于 max、不高于笛卡尔）；无键 = 笛卡尔积。多重性并集
    /// 透传（键变量 join 后单重——保留较小侧）。
    /// 批 BD（ADR-BD2）：单共享键且两侧谓语归属在手时查 pair_count 真实
    /// 共现——join 基数 = min(pair_count, 乘积估计)（真实值收紧上界；查询
    /// reorder 中 estimate_join 调用面 keys 恒空〔BGP 折叠不回填 keys〕——
    /// 消费点经 estimate_* 的库层 API，SPQ-227 锁）
    /// 批 BF（ADR-BF1）：pair 选择性衰减——同一 (p1,p2) 对在一次贪心链中
    /// 只消费一次（join 产物 consumed_pairs 继承左右并集 + 新消费对；已
    /// 消费对跳过收紧——重复 min 收紧把同一共现证据重复计价致基数虚低）
    fn estimate_join(
        &self,
        left: &Estimate,
        right: &Estimate,
        keys: &[Variable],
        graph: &crate::algebra::GraphName,
    ) -> Estimate {
        let (l, r) = (left.cardinality, right.cardinality);
        let mut card = if keys.is_empty() {
            l * r
        } else {
            let mut denom = 1.0f64;
            for k in keys {
                let dvl = left
                    .multiplicities
                    .iter()
                    .find(|(v, _)| v == k)
                    .map(|(_, d)| *d)
                    .unwrap_or(0.0);
                let dvr = right
                    .multiplicities
                    .iter()
                    .find(|(v, _)| v == k)
                    .map(|(_, d)| *d)
                    .unwrap_or(0.0);
                // 两侧 distinct 均缺席时该键不贡献分母（保守高估而非低估）
                let dv = dvl.max(dvr);
                if dv > 1.0 {
                    denom *= dv;
                }
            }
            (l * r / denom).clamp(l.max(r), l.max(r).max(l * r))
        };
        card = card.max(0.5);
        // 批 BF（ADR-BF1）：消费对并集继承（去重——贪心链左恒为累积侧，
        // 同对重复出现时 containment 查得中）
        let mut consumed = left.consumed_pairs.clone();
        for cp in &right.consumed_pairs {
            if !consumed.contains(cp) {
                consumed.push(cp.clone());
            }
        }
        // 批 BD（ADR-BD2）：单键 + 两侧谓语归属 → pair_count 真实共现收紧
        if keys.len() == 1 {
            let k = &keys[0];
            let pl = left
                .var_predicates
                .iter()
                .find(|(v, _)| v == k)
                .map(|(_, p)| p.clone());
            let pr = right
                .var_predicates
                .iter()
                .find(|(v, _)| v == k)
                .map(|(_, p)| p.clone());
            if let (Some(pl), Some(pr)) = (pl, pr) {
                // 批 BF（ADR-BF1）：已消费对跳过收紧（只消费一次）
                if !consumed.contains(&(pl.clone(), pr.clone())) {
                    // 批 BE（ADR-BE2）：图上下文分桶——Named 查 predicate_pair_in
                    //（缺席回退默认图 pair_count）；Default 直查
                    let pc = match graph {
                        crate::algebra::GraphName::Named(g)
                        | crate::algebra::GraphName::DefaultSource(g) => {
                            self.stats.as_deref().and_then(|s| {
                                s.predicate_pair_in(&pl, &pr, g)
                                    .or_else(|| s.pair_count(&pl, &pr))
                            })
                        }
                        _ => self.stats.as_deref().and_then(|s| s.pair_count(&pl, &pr)),
                    };
                    if let Some(pc) = pc {
                        card = card.min(pc as f64).max(0.5);
                        consumed.push((pl, pr));
                    }
                }
            }
        }
        // 多重性并集：键变量取两侧较小（join 后单重化），非键透传
        let mut mult = left.multiplicities.clone();
        for (v, d) in &right.multiplicities {
            if let Some(existing) = mult.iter_mut().find(|(ev, _)| ev == v) {
                existing.1 = existing.1.min(*d);
            } else {
                mult.push((v.clone(), *d));
            }
        }
        // 批 BD：变量谓语归属并集透传（多级 join 链式消费）
        let mut vps = left.var_predicates.clone();
        for (v, p) in &right.var_predicates {
            if !vps.iter().any(|(ev, _)| ev == v) {
                vps.push((v.clone(), p.clone()));
            }
        }
        Estimate {
            cardinality: card,
            multiplicities: mult,
            var_predicates: vps,
            consumed_pairs: consumed,
        }
    }

    fn stats_provider(&self) -> Option<&dyn StatisticsProvider> {
        self.stats.as_deref().map(|s| s as &dyn StatisticsProvider)
    }
}

/// 单模式估计：stats Some 时统计驱动（批 BA ADR-BA2 映射 + 批 BC 命名图
/// 分桶 + multiplicities 填充）；缺该谓语统计或 stats None → 权重表回退（现状）
pub fn estimate(
    pat: &TriplePattern,
    bound: &BindingContext,
    stats: Option<&dyn StatisticsProvider>,
) -> Estimate {
    estimate_in(pat, bound, &crate::algebra::GraphName::Default, stats)
}

/// 带图上下文的单模式估计（批 BC ADR-BC1——Named 图优先 predicate_*_in
/// 分桶值，缺席回退默认图值〔union 语义近似〕；Default 不变）
pub fn estimate_in(
    pat: &TriplePattern,
    bound: &BindingContext,
    graph: &crate::algebra::GraphName,
    stats: Option<&dyn StatisticsProvider>,
) -> Estimate {
    if let Some(e) = stats_driven(pat, bound, graph, stats) {
        return e;
    }
    Estimate {
        cardinality: f64::from(pattern_weight(pat, bound)),
        multiplicities: vec![],
        var_predicates: vec![],
        consumed_pairs: vec![],
    }
}

/// 批 BA（ADR-BA2）+ 批 BC（命名图/multiplicities）：统计驱动映射——谓语为
/// 常量 IRI 且统计在手时：`(?s p ?o)` 全自由 → total；`(?s p O)` 宾语常量 →
/// total / max(distinct_o, 1)（均匀假设下界）；`(S p ?o)` 主语常量 →
/// total / max(distinct_s, 1)。**multiplicities 填充**（批 BC ADR-BC2）：
/// 输出变量 distinct 估计（自由 s → ds、自由 o → do；常量侧收紧 min(card, dv)）
/// ——estimate_join 选择度乘积消费。批 BC 命名图：Named(g) 且分桶在手 →
/// 分桶值；缺席回退默认图值。**缺统计不臆造**（回退权重表）。
/// 批 AZ score 特案不受统计覆盖（属性函数非数据谓语——恒走权重 200 殿后）
/// 批 BF（ADR-BF2）：变量谓语（解析器 `?v` 占位编码）归属展开——全部谓语
/// 逐个估计取 min（见 var_pred_estimate）
fn stats_driven(
    pat: &TriplePattern,
    bound: &BindingContext,
    graph: &crate::algebra::GraphName,
    stats: Option<&dyn StatisticsProvider>,
) -> Option<Estimate> {
    let stats = stats?;
    let p = match &pat.p {
        PredicatePat::Iri(s) => NamedNode::new(s.clone()),
        // #143（修正 ADR-BF2）：变量谓语按已绑定/开放谓语区分，采用求和或均值估计
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => {
            return var_pred_estimate(pat, v, bound, graph, stats);
        }
        _ => return None, // 复杂属性路径：统计不可用
    };
    if s_is_rena_score(&p) {
        return None; // 属性函数非数据谓语——权重特案路径
    }
    let (total, ds, do_) = resolve_pred_stats(stats, &p, graph)?;
    let s_bound = is_bound(&pat.s, bound);
    let o_bound = is_bound(&pat.o, bound);
    let card = binding_card(total, ds, do_, s_bound, o_bound);
    // 批 BC：multiplicities（var → distinct 估计）
    let mut mult: Vec<(Variable, f64)> = Vec::new();
    let s_free = matches!(&pat.s, TermPat::Var(v) if !is_bound(&pat.s, bound));
    let o_free = matches!(&pat.o, TermPat::Var(v) if !is_bound(&pat.o, bound));
    if let TermPat::Var(v) = &pat.s {
        let dv = if s_free { ds as f64 } else { card };
        mult.push((Variable(v.clone()), dv.min(card)));
    }
    if let TermPat::Var(v) = &pat.o {
        let dv = if o_free { do_ as f64 } else { card };
        mult.push((Variable(v.clone()), dv.min(card)));
    }
    // 批 BD：变量谓语归属（join 共现消费键——谓语常量时填充）
    let var_preds: Vec<(Variable, NamedNode)> = match &pat.p {
        PredicatePat::Iri(_) => [Some(&pat.s), Some(&pat.o)]
            .into_iter()
            .flatten()
            .filter_map(|t| match t {
                TermPat::Var(v) => Some((Variable(v.clone()), p.clone())),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(Estimate {
        cardinality: card,
        multiplicities: mult,
        var_predicates: var_preds,
        consumed_pairs: vec![],
    })
}

/// 谓语统计解析（常量/变量谓语共源）：Named 图分桶优先（批 BC ADR-BC1
/// 口径——分桶 total 在手用分桶三元组、缺席回退默认图值〔union 语义近似〕）；
/// 默认图 total 缺席 → None（调用方回退权重表/跳过该谓语）
fn resolve_pred_stats(
    stats: &dyn StatisticsProvider,
    p: &NamedNode,
    graph: &crate::algebra::GraphName,
) -> Option<(u64, u64, u64)> {
    if let crate::algebra::GraphName::Named(g) | crate::algebra::GraphName::DefaultSource(g) = graph
    {
        if let Some(t) = stats.predicate_total_in(p, g) {
            return Some((
                t,
                stats
                    .predicate_distinct_subject_in(p, g)
                    .unwrap_or(1)
                    .max(1),
                stats.predicate_distinct_object_in(p, g).unwrap_or(1).max(1),
            ));
        }
    }
    let total = stats.predicate_total(p)?;
    Some((
        total,
        stats.predicate_distinct_subject(p).unwrap_or(1).max(1),
        stats.predicate_distinct_object(p).unwrap_or(1).max(1),
    ))
}

/// 绑定态基数公式（常量/变量谓语共源）：全自由 → total；宾语绑定 →
/// total/do；主语绑定 → total/ds；双绑定 → total/(ds×do) 下限 1；统一
/// 0.5 下限（card.max(0.5)——批 BC 既有口径）
fn binding_card(total: u64, ds: u64, do_: u64, s_bound: bool, o_bound: bool) -> f64 {
    let card = match (s_bound, o_bound) {
        (false, false) => total as f64,
        (false, true) => total as f64 / do_ as f64,
        (true, false) => total as f64 / ds as f64,
        (true, true) => (total as f64 / (ds as f64 * do_ as f64)).max(1.0),
    };
    card.max(0.5)
}

/// #143（修正 ADR-BF2）：变量谓语估计——按谓语变量 `?p` 是否已在上下文绑定分支：
/// - `?p` 未绑定（开放谓语）：全图（或对应命名图分桶 `all_predicates_in`）全部谓语
///   之和近似总三元组规模（`sum_total`），并按全部已知谓语最大 `ds`/`do_` 估计
///   主/宾绑定选择度（避免旧 `min` 把 `?s ?p ?o` 错估到低基数谓语、反超 `rdf:type`）
/// - `?p` 已绑定：对已知谓语 `binding_card` 取均值
fn var_pred_estimate(
    pat: &TriplePattern,
    pred_token: &str,
    bound: &BindingContext,
    graph: &crate::algebra::GraphName,
    stats: &dyn StatisticsProvider,
) -> Option<Estimate> {
    let s_bound = is_bound(&pat.s, bound);
    let p_var = pred_token.strip_prefix('?').unwrap_or(pred_token);
    let p_bound = bound.bound_vars.contains(&Variable(p_var.to_string()));
    let o_bound = is_bound(&pat.o, bound);
    let preds = match graph {
        crate::algebra::GraphName::Named(g) | crate::algebra::GraphName::DefaultSource(g) => {
            let in_graph = stats.all_predicates_in(g);
            if in_graph.is_empty() {
                stats.all_predicates()
            } else {
                in_graph
            }
        }
        _ => stats.all_predicates(),
    };
    let mut sum_total: u64 = 0;
    let mut max_ds: u64 = 0;
    let mut max_do: u64 = 0;
    let mut sum_card = 0.0f64;
    let mut count = 0usize;
    for p in preds {
        // 逐谓语解析统计（图上下文分桶同常量谓语路径）；缺统计谓语跳过
        let Some((total, ds, do_)) = resolve_pred_stats(stats, &p, graph) else {
            continue;
        };
        sum_total = sum_total.saturating_add(total);
        max_ds = max_ds.max(ds);
        max_do = max_do.max(do_);
        if p_bound {
            sum_card += binding_card(total, ds, do_, s_bound, o_bound);
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    let card = if p_bound {
        (sum_card / count as f64).max(0.5)
    } else {
        binding_card(sum_total, max_ds.max(1), max_do.max(1), s_bound, o_bound)
    };
    Some(Estimate {
        cardinality: card,
        multiplicities: vec![],
        var_predicates: vec![],
        consumed_pairs: vec![],
    })
}

fn s_is_rena_score(p: &NamedNode) -> bool {
    p.0.as_str() == crate::exec::physical::RENA_SCORE
}

/// 模式权重（值越小越先执行）
fn pattern_weight(p: &TriplePattern, bound: &BindingContext) -> u32 {
    // 批 AZ（ADR-AZ3）：rena:score 基数特案——恒 200 排最后（全图主语基数
    // N 病态 + 打分昂贵殿后，见 RENA_SCORE_WEIGHT 注释）
    if matches!(&p.p, PredicatePat::Iri(s) if s == crate::exec::physical::RENA_SCORE) {
        return RENA_SCORE_WEIGHT;
    }
    let s_bound = is_bound(&p.s, bound);
    let o_bound = is_bound(&p.o, bound);
    let is_rdf_type = matches!(&p.p, PredicatePat::Iri(s) if s == RDF_TYPE);
    let p_const = match &p.p {
        PredicatePat::Iri(_) => true,
        PredicatePat::Path(PathExpr::Iri(v)) => v
            .strip_prefix('?')
            .is_some_and(|pv| bound.bound_vars.contains(&Variable(pv.to_string()))),
        _ => false,
    };
    if is_rdf_type {
        if !s_bound && o_bound {
            return 5; // (?x rdf:type TERM)
        }
        if !s_bound && !o_bound {
            return 50; // (?x rdf:type ?T)
        }
    }
    match (s_bound, p_const, o_bound) {
        (true, true, _) => 2, // SP?
        (true, _, true) => 2, // S?O
        (_, true, true) => 3, // ?PO
        (true, _, _) => 10,   // S??
        (_, _, true) => 20,   // ??O
        (_, true, _) => 30,   // ?P?
        _ => 100,             // ???
    }
}

/// 项是否已绑定：常量恒绑定；变量查绑定上下文
fn is_bound(t: &TermPat, ctx: &BindingContext) -> bool {
    match t {
        TermPat::Var(v) => ctx.bound_vars.contains(&Variable(v.clone())),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score_pat() -> TriplePattern {
        TriplePattern {
            s: TermPat::Var("node".to_string()),
            p: PredicatePat::Iri("https://rena.dev/fn#score".to_string()),
            o: TermPat::Literal("m@1".to_string(), None, None, None),
        }
    }

    /// 覆盖:测试设计批 AZ 段 SPQ-218（权重特案单测：score 模式恒 200，
    /// 大于全变量 ??? 的 100——join 序排最后；绑定态不放宽）
    #[test]
    fn spq218_rena_score_weight_trails_all() {
        let unbound = BindingContext::default();
        assert_eq!(pattern_weight(&score_pat(), &unbound), 200);

        // 全变量 ??? 模式 = 100（既有最大档）——score 特案 200 > 100
        //（变量谓语经 parser 的 PathExpr::Iri("?v") 占位编码，plan_pattern 注）
        let free = TriplePattern {
            s: TermPat::Var("x".to_string()),
            p: PredicatePat::Path(crate::ast::PathExpr::Iri("?p".to_string())),
            o: TermPat::Var("y".to_string()),
        };
        assert_eq!(pattern_weight(&free, &unbound), 100);
        assert!(pattern_weight(&score_pat(), &unbound) > pattern_weight(&free, &unbound));

        // 绑定态恒 200（打分昂贵殿后，不分绑定态——ADR-AZ3 裁决）
        let bound = BindingContext {
            bound_vars: [Variable("node".to_string())].into_iter().collect(),
        };
        assert_eq!(pattern_weight(&score_pat(), &bound), 200);

        // 非 score 谓语不受特案影响（回归锚：rdf:type 特案逐字保持）
        let ty = TriplePattern {
            s: TermPat::Var("x".to_string()),
            p: PredicatePat::Iri(RDF_TYPE.to_string()),
            o: TermPat::Var("T".to_string()),
        };
        assert_eq!(pattern_weight(&ty, &unbound), 50);
    }

    /// 覆盖:测试设计批 BA 段（ADR-BA2 统计驱动映射：全自由 → total /
    /// 主语常量 → total/ds / 宾语常量 → total/do / 缺统计回退权重表 /
    /// score 属性函数不走统计）
    #[test]
    fn ba2_stats_driven_estimate_mapping() {
        use super::super::MemStatsProvider;
        use rena_storage::{Dataset, MemoryDataset, WriteTx};
        // 已知小图：p1 × 4（主语 a/b/c/d、宾语 x/y）、p2 × 1
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().expect("tx");
        let p1 = rena_rdf::term::NamedNode::new("https://ex.dev/p1".to_string());
        let p2 = rena_rdf::term::NamedNode::new("https://ex.dev/p2".to_string());
        let n = |s: &str| {
            rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(format!(
                "https://ex.dev/{s}"
            )))
        };
        for (s, o) in [("a", "x"), ("b", "x"), ("c", "y"), ("d", "y")] {
            tx.insert(&rena_rdf::term::Quad::triple(n(s), p1.clone(), n(o)))
                .expect("ins");
        }
        tx.insert(&rena_rdf::term::Quad::triple(n("a"), p2.clone(), n("z")))
            .expect("ins");
        tx.commit().expect("commit");
        let g = ds.default_graph().expect("g");
        let stats = MemStatsProvider::collect(&g);

        // 全自由 (?s p1 ?o) → total = 4
        let unbound = BindingContext::default();
        let free = TriplePattern {
            s: TermPat::Var("s".to_string()),
            p: PredicatePat::Iri("https://ex.dev/p1".to_string()),
            o: TermPat::Var("o".to_string()),
        };
        assert_eq!(estimate(&free, &unbound, Some(&stats)).cardinality, 4.0);

        // 主语常量 (a p1 ?o) → total/ds = 4/4 = 1
        let s_const = TriplePattern {
            s: TermPat::Iri("https://ex.dev/a".to_string()),
            p: PredicatePat::Iri("https://ex.dev/p1".to_string()),
            o: TermPat::Var("o".to_string()),
        };
        assert_eq!(estimate(&s_const, &unbound, Some(&stats)).cardinality, 1.0);

        // 宾语常量 (?s p1 x) → total/do = 4/2 = 2
        let o_const = TriplePattern {
            s: TermPat::Var("s".to_string()),
            p: PredicatePat::Iri("https://ex.dev/p1".to_string()),
            o: TermPat::Iri("https://ex.dev/x".to_string()),
        };
        assert_eq!(estimate(&o_const, &unbound, Some(&stats)).cardinality, 2.0);

        // 缺统计（p3 无数据）→ 回退权重表（?P? 常量谓语 = 30）
        let miss = TriplePattern {
            s: TermPat::Var("s".to_string()),
            p: PredicatePat::Iri("https://ex.dev/p3".to_string()),
            o: TermPat::Var("o".to_string()),
        };
        assert_eq!(estimate(&miss, &unbound, Some(&stats)).cardinality, 30.0);

        // score 属性函数不走统计（恒权重 200 殿后——批 AZ 特案保持）
        assert_eq!(
            estimate(&score_pat(), &unbound, Some(&stats)).cardinality,
            200.0
        );

        // stats None = 现状权重表逐字（回归锚）
        assert_eq!(estimate(&free, &unbound, None).cardinality, 30.0);
    }

    /// 覆盖:测试设计批 BC 段（ADR-BC2：estimate_join 选择度乘积 + clamp +
    /// multiplicities 填充与键单重化）
    #[test]
    fn bc2_join_selectivity_product() {
        use crate::algebra::Variable as AlgVar;
        let est = crate::optimize::estimate::HeuristicEstimator { stats: None };
        let mk = |c: f64, m: Vec<(&str, f64)>| Estimate {
            cardinality: c,
            multiplicities: m
                .into_iter()
                .map(|(v, d)| (AlgVar(v.to_string()), d))
                .collect(),
            var_predicates: vec![],
            consumed_pairs: vec![],
        };
        // 有键乘积：l=100 dv(k)=10 × r=50 dv(k)=5 → 100*50/max(10,5)=500，clamp [100, 5000] → 500
        let e = est.estimate_join(
            &mk(100.0, vec![("k", 10.0)]),
            &mk(50.0, vec![("k", 5.0)]),
            &[AlgVar("k".to_string())],
            &crate::algebra::GraphName::Default,
        );
        assert_eq!(e.cardinality, 500.0);
        // 无键笛卡尔：100 × 50 = 5000
        let e2 = est.estimate_join(
            &mk(100.0, vec![]),
            &mk(50.0, vec![]),
            &[],
            &crate::algebra::GraphName::Default,
        );
        assert_eq!(e2.cardinality, 5000.0);
        // 键单重化：join 后 k 的多重性取两侧较小（min(10,5)=5）
        assert_eq!(
            e.multiplicities
                .iter()
                .find(|(v, _)| v.0 == "k")
                .map(|(_, d)| *d),
            Some(5.0)
        );
        // 一侧 dv 缺席（0.0）→ 不贡献分母（保守高估）：100*50/max(0,5)=1000
        let e3 = est.estimate_join(
            &mk(100.0, vec![("k", 0.0)]),
            &mk(50.0, vec![("k", 5.0)]),
            &[AlgVar("k".to_string())],
            &crate::algebra::GraphName::Default,
        );
        assert_eq!(e3.cardinality, 1000.0);
        // 多键分母连乘：k1 dv=10、k2 dv=4 → 100*50/(10*4)=125，clamp [100,5000] → 125
        let keys = [AlgVar("k1".to_string()), AlgVar("k2".to_string())];
        let e4 = est.estimate_join(
            &mk(100.0, vec![("k1", 10.0), ("k2", 4.0)]),
            &mk(50.0, vec![("k1", 8.0), ("k2", 4.0)]),
            &keys,
            &crate::algebra::GraphName::Default,
        );
        assert_eq!(e4.cardinality, 125.0);
    }
}
