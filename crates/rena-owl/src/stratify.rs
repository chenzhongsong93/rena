//! 依赖图 + stratification（详设 §3.4.6 语义落地；实现形态等价性论证见计划 T1 目标段：
//! 定点提升法 ≡ SCC 凝聚 + DAG 最长路，closed 边环 = 含 closed 边的 SCC）

use crate::error::ReasonerError;
use crate::rule::{validate_rule, BodyAtom, Rule, RuleHead, RuleTerm};
use rena_rdf::term::Term;
use std::collections::HashSet;

/// 依赖图（详设 §3.4.7③：open 边 label=0 / closed 边 label=1）。
/// 边 i→j 语义：规则 i 的体可能消费规则 j 的头产出（i 依赖 j，j 须先/同层求值）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DepGraph {
    pub open: Vec<HashSet<usize>>,
    pub closed: Vec<HashSet<usize>>,
}

/// 编译产物（规则 + 依赖图 + stratum 表；详设 §3.4.7⑤ / 实体模型 RuleSet 的 v1 形态）
#[derive(Debug, Clone)]
pub struct CompiledRules {
    pub rules: Vec<Rule>,
    pub dep_graph: DepGraph,
    pub strata: Vec<u32>,
    pub max_stratum: u32,
}

/// 体原子谓语与头原子谓语可能合一（双 const 按 IRI 相等；任一侧变量保守为真）
fn pred_may_unify(body_p: &RuleTerm, head_p: &RuleTerm) -> bool {
    match (body_p, head_p) {
        (RuleTerm::Const(Term::NamedNode(a)), RuleTerm::Const(Term::NamedNode(b))) => a == b,
        (RuleTerm::Const(_), RuleTerm::Const(_)) => false,
        _ => true,
    }
}

/// 依赖图构建：逐 (规则 i 体原子 × 规则 j 头原子) 谓语可合一性连边；冲突头无产出，不作依赖目标
pub fn build_dep_graph(rules: &[Rule]) -> DepGraph {
    let n = rules.len();
    let mut g = DepGraph {
        open: vec![HashSet::new(); n],
        closed: vec![HashSet::new(); n],
    };
    for (i, r) in rules.iter().enumerate() {
        for (j, q) in rules.iter().enumerate() {
            let RuleHead::Triples(heads) = &q.head else {
                continue;
            };
            for ba in &r.body {
                match ba {
                    BodyAtom::Pos(t) => {
                        if heads.iter().any(|h| pred_may_unify(&t.p, &h.p)) {
                            g.open[i].insert(j);
                        }
                    }
                    BodyAtom::Neg(t) => {
                        if heads.iter().any(|h| pred_may_unify(&t.p, &h.p)) {
                            g.closed[i].insert(j);
                        }
                    }
                    BodyAtom::Builtin(_) => {}
                }
            }
        }
    }
    g
}

/// 合并图（open ∪ closed）可达性（规则数小，BFS 即可）
fn reachable(g: &DepGraph, from: usize) -> Vec<bool> {
    let n = g.open.len();
    let mut seen = vec![false; n];
    let mut queue = vec![from];
    seen[from] = true;
    while let Some(u) = queue.pop() {
        for w in g.open[u].iter().chain(g.closed[u].iter()) {
            if !seen[*w] {
                seen[*w] = true;
                queue.push(*w);
            }
        }
    }
    seen
}

/// stratification：closed 边环 → StratificationError（环 = 含 closed 边的 SCC，清单精确）；
/// 否则 SCC 凝聚 DAG 最长路求 stratum（open +0 / closed +1；SCC 内同层——open 环合法如 scm-sco）
pub fn stratify(rules: &[Rule], g: &DepGraph) -> Result<Vec<u32>, ReasonerError> {
    let n = rules.len();
    // ①SCC（双向可达）
    let reach: Vec<Vec<bool>> = (0..n).map(|u| reachable(g, u)).collect();
    let mut scc_id = vec![usize::MAX; n];
    let mut sccs: Vec<Vec<usize>> = Vec::new();
    for u in 0..n {
        if scc_id[u] != usize::MAX {
            continue;
        }
        let members: Vec<usize> = (0..n).filter(|&w| reach[u][w] && reach[w][u]).collect();
        let id = sccs.len();
        for &m in &members {
            scc_id[m] = id;
        }
        sccs.push(members);
    }
    // ②SCC 内含 closed 边（含自环）→ 不可分层
    for members in &sccs {
        let member_set: HashSet<usize> = members.iter().copied().collect();
        let has_internal_closed = members
            .iter()
            .any(|&u| g.closed[u].iter().any(|w| member_set.contains(w)));
        if has_internal_closed {
            let mut names: Vec<String> = members.iter().map(|&i| rules[i].id.to_string()).collect();
            names.sort();
            return Err(ReasonerError::StratificationError { cycle: names });
        }
    }
    // ③凝聚 DAG 最长路（批 T ADR-T4，Debt #19 清偿：memo DFS 递归 → Kahn 拓扑序
    // 倒序松弛——SCC 链长 = 递归深度面关闭，O(V+E) 零递归；DAG 由②保证无环）
    let k = sccs.len();
    // 凝聚边（去重）：s →(w) t，w = 0 open / 1 closed；dist(s) = max(dist(t) + w)
    let mut adj: Vec<Vec<(usize, u32)>> = vec![Vec::new(); k];
    let mut indeg = vec![0u32; k];
    let mut seen_edge = std::collections::HashSet::new();
    for (s, members) in sccs.iter().enumerate() {
        for &u in members {
            for (w, weight) in g.open[u]
                .iter()
                .map(|&w| (w, 0u32))
                .chain(g.closed[u].iter().map(|&w| (w, 1u32)))
            {
                let t = scc_id[w];
                if t != s && seen_edge.insert((s, t, weight)) {
                    // 同对 SCC 的 open/closed 双边保留各自权重（取 max 时 closed +1 生效）
                    adj[s].push((t, weight));
                    indeg[t] += 1;
                }
            }
        }
    }
    // Kahn 拓扑序（零入度先行），倒序即「后继先于前驱」松弛序
    let mut queue: std::collections::VecDeque<usize> = (0..k).filter(|&s| indeg[s] == 0).collect();
    let mut topo = Vec::with_capacity(k);
    while let Some(s) = queue.pop_front() {
        topo.push(s);
        for &(t, _) in &adj[s] {
            indeg[t] -= 1;
            if indeg[t] == 0 {
                queue.push_back(t);
            }
        }
    }
    let mut dist = vec![0u32; k];
    for &s in topo.iter().rev() {
        let mut best = 0u32;
        for &(t, w) in &adj[s] {
            best = best.max(dist[t].saturating_add(w));
        }
        dist[s] = best;
    }
    Ok((0..n).map(|u| dist[scc_id[u]]).collect())
}

/// 注册面配额（批 T ADR-T4，Debt #19 清偿）：规则数 / 层数双上限——
/// 用户规则库注册（SrlText/Custom）经 compile_with_limits 守卫；库级默认口径
/// compile() = 下值。build_dep_graph O(n²) 面以规则数上限收口（10_000 规则
/// 注册期一次性 ≈ 5e7 合一探测，实测秒级内——管理面低频操作可承受）
pub const DEFAULT_MAX_RULES: usize = 10_000;
/// 层数上限（NAF 深度护栏；OWL RL 内嵌库 = 全 stratum 0）
pub const DEFAULT_MAX_STRATA: u32 = 1_000;

/// 注册期统一入口（T2 DatalogEngine::register_ruleset 消费）：
/// 安全校验 → 依赖图 → 分层；任一步失败 = 注册拒绝（详设 §3.4.7 流程）
pub fn compile(rules: Vec<Rule>) -> Result<CompiledRules, ReasonerError> {
    compile_with_limits(rules, DEFAULT_MAX_RULES, DEFAULT_MAX_STRATA)
}

/// 配额参数化注册入口（批 T ADR-T4）：超限 fail-closed 注册拒绝
pub fn compile_with_limits(
    rules: Vec<Rule>,
    max_rules: usize,
    max_strata: u32,
) -> Result<CompiledRules, ReasonerError> {
    if rules.len() > max_rules {
        return Err(ReasonerError::QuotaExceeded {
            what: "注册规则数",
            actual: rules.len() as u64,
            max: max_rules as u64,
        });
    }
    for r in &rules {
        validate_rule(r)?;
    }
    let dep_graph = build_dep_graph(&rules);
    let strata = stratify(&rules, &dep_graph)?;
    let max_stratum = strata.iter().copied().max().unwrap_or(0);
    if max_stratum + 1 > max_strata {
        return Err(ReasonerError::QuotaExceeded {
            what: "注册规则层数",
            actual: u64::from(max_stratum) + 1,
            max: u64::from(max_strata),
        });
    }
    Ok(CompiledRules {
        rules,
        dep_graph,
        strata,
        max_stratum,
    })
}
