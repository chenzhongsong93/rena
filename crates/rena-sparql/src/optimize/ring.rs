//! 环形 BGP 识别与 WCOJ 路由（批 CE-A1，P2 #17 移门回拉；ADR-D7 占位兑现）。
//!
//! - **环形识别**（[`detect_ring`]）：以三元组模式为超边、共享变量为连接
//!   建变量共现图，GYO 消元（反复摘除含独占变量的模式）——残余 ≥3 原子
//!   即环核（三角形以上）。变量谓语原子保守排除（不参与成环）；常量参与
//!   环计数（常量位不成变量但原子仍可成环边）。
//! - **AGM 界路由**（[`should_route`]）：环均匀分数边覆盖 x_i=1/2 ⇒
//!   AGM = √(∏|R_i|)；与二元 join 链估计（估计器逐次 estimate_join 累积）
//!   比较，**严格** AGM×4 < binary 才路由（原文「优于 4×」钉版；SPQ-281/282）。

use crate::algebra::{GraphName, TriplePattern, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::optimize::{BindingContext, CardinalityEstimator};
use std::collections::HashMap;

/// 路由阈值（原文「AGM 估计优于二元 join 4× 时路由 LFTJ」——严格小于）
pub const WCOJ_ROUTE_FACTOR: f64 = 4.0;

/// 环核：参与环的原子 + 环上变量序（度降序、同度名字典序——确定性钉版，
/// SPQ-276）
#[derive(Debug, Clone)]
pub struct Ring {
    pub atoms: Vec<TriplePattern>,
    pub var_order: Vec<Variable>,
}

/// 模式的变量位（s/o；谓语位变量 ⇒ 原子不合格，调用点已排除）
fn pat_vars(p: &TriplePattern) -> Vec<String> {
    let mut out = Vec::new();
    if let TermPat::Var(v) = &p.s {
        out.push(v.clone());
    }
    if let TermPat::Var(v) = &p.o {
        out.push(v.clone());
    }
    out
}

/// 原子合格性：谓语位变量（`PredicatePat::Path(PathExpr::Iri("?v"))` 占位
/// 编码）保守排除——变量谓语模式的索引形态与 LFTJ 逐变量交不兼容；
/// 自环原子（s/o 同一变量）同排除（度计数与投影列映射的同位双绑边界，
/// 保守不成环 = 回退二元路径，语义恒正确）
fn eligible(p: &TriplePattern) -> bool {
    if !matches!(&p.p, PredicatePat::Iri(_)) {
        return false;
    }
    // 主会话核验捕获（批 CE-A1 残留回归双例）：属性函数谓语与 RDF 1.2
    // triple term / reified 项位原子排除——它们的匹配语义不是索引扫描
    //（ScoreScan/KnnScan 路由 / reifier join 双约束），进环即被
    // execute_scan 当普通谓语吃掉（SPQ-142/SPQ-217 红步实证）
    if let PredicatePat::Iri(iri) = &p.p {
        const FN: &str = "https://rena.dev/fn#";
        if iri.starts_with(FN) {
            return false;
        }
    }
    let has_tt = |t: &TermPat| matches!(t, TermPat::TripleTerm(_) | TermPat::Reified(_));
    if has_tt(&p.s) || has_tt(&p.o) {
        return false;
    }
    !matches!((&p.s, &p.o), (TermPat::Var(a), TermPat::Var(b)) if a == b)
}

/// GYO 消元环形识别：反复摘除「含独占变量（全模式集仅出现一次）」的模式；
/// 收敛后残余 ≥3 模式 ⇒ 环核（每变量度 ≥2 = 环判据）。
pub fn detect_ring(pats: &[TriplePattern]) -> Option<Ring> {
    let mut rest: Vec<TriplePattern> = pats.iter().filter(|p| eligible(p)).cloned().collect();
    loop {
        let mut count: HashMap<String, usize> = HashMap::new();
        for p in &rest {
            for v in pat_vars(p) {
                *count.entry(v).or_default() += 1;
            }
        }
        let before = rest.len();
        rest.retain(|p| pat_vars(p).into_iter().all(|v| count[&v] >= 2));
        if rest.len() == before {
            break;
        }
    }
    if rest.len() < 3 {
        return None;
    }
    // 排除仅靠一元常量过滤模式（如 `?r a :Type`）凑齐度>=2的树/星形结构：
    // 真正成环必须在其二元连接子图（两端均为不同变量的模式构成的无向多重图）中存在 2-core 环。
    if !binary_edges_have_cycle(&rest) {
        return None;
    }
    // 环上变量 = 残余模式内度 ≥2 的变量；序 = 度降序、同度名字典序（确定性）
    let mut deg: HashMap<String, usize> = HashMap::new();
    for p in &rest {
        for v in pat_vars(p) {
            *deg.entry(v).or_default() += 1;
        }
    }
    let mut vars: Vec<String> = deg.into_keys().collect();
    let deg_of = |v: &str| {
        rest.iter()
            .filter(|p| pat_vars(p).contains(&v.to_string()))
            .count()
    };
    vars.sort_by(|a, b| deg_of(b).cmp(&deg_of(a)).then_with(|| a.cmp(b)));
    // 注意：不要求变量数 ≥3——两变量三原子（?a p ?b . ?b p ?a . ?a p :X）
    // 同为环（GYO 残余判据 = 原子数 ≥3 且每变量度 ≥2，SPQ-287 锚）
    Some(Ring {
        atoms: rest,
        var_order: vars.into_iter().map(Variable).collect(),
    })
}

/// AGM×4 严格路由判定：AGM = √(∏|R_i|)（环上原子逐个 estimate_pattern，
/// 空绑定上下文）；二元链估计 = 环原子按环序逐次 estimate_join 累积
///（keys = 相邻共享变量）。stats 缺失时估计器退化权重表——判定口径与
/// reorder 同源（同一注入估计器）。
pub fn should_route(ring: &Ring, est: &dyn CardinalityEstimator, graph: &GraphName) -> bool {
    let bound = BindingContext::default();
    let mut prod = 1.0f64;
    let mut binary: Option<crate::optimize::Estimate> = None;
    for atom in &ring.atoms {
        let e = est.estimate_pattern(atom, &bound, graph);
        prod *= e.cardinality.max(0.0);
        binary = Some(match binary {
            None => e,
            Some(prev) => {
                let keys: Vec<Variable> = shared_vars(&prev, atom);
                est.estimate_join(&prev, &e, &keys, graph)
            }
        });
    }
    let agm = prod.sqrt();
    let binary_card = binary.map(|b| b.cardinality).unwrap_or(f64::INFINITY);
    agm * WCOJ_ROUTE_FACTOR < binary_card
}

/// 累积估计产物的变量集 ∩ 当前模式变量（estimate_join 的 keys 参数）
fn shared_vars(acc: &crate::optimize::Estimate, pat: &TriplePattern) -> Vec<Variable> {
    let acc_vars: std::collections::HashSet<&str> = acc
        .multiplicities
        .iter()
        .map(|(v, _)| v.0.as_str())
        .chain(acc.var_predicates.iter().map(|(v, _)| v.0.as_str()))
        .collect();
    pat_vars(pat)
        .into_iter()
        .filter(|v| acc_vars.contains(v.as_str()))
        .map(Variable)
        .collect()
}

/// 二元连接子图（两端为不同变量的模式构成的无向多重图）是否存在 2-core 环。
/// 剥除度数 < 2 的悬挂顶点与边，若残余非空则确有至少一个环；仅由树形二元连接+
/// 一元常量过滤模式（如 `?r a :Type`）凑齐总度数 >= 2 的情形返回 false。
fn binary_edges_have_cycle(atoms: &[TriplePattern]) -> bool {
    let mut edges: Vec<(String, String)> = Vec::new();
    for p in atoms {
        let vars = pat_vars(p);
        if vars.len() == 2 && vars[0] != vars[1] {
            edges.push((vars[0].clone(), vars[1].clone()));
        }
    }
    if edges.len() < 2 {
        return false;
    }
    loop {
        let mut deg: HashMap<String, usize> = HashMap::new();
        for (u, v) in &edges {
            *deg.entry(u.clone()).or_default() += 1;
            *deg.entry(v.clone()).or_default() += 1;
        }
        let before = edges.len();
        edges.retain(|(u, v)| deg[u] >= 2 && deg[v] >= 2);
        if edges.len() == before {
            break;
        }
    }
    !edges.is_empty()
}
