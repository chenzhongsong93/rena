//! 批 AO（ADR-AO2）：rena:ppr 属性函数——PPR（Personalized PageRank）核心。
//!
//! 设计圣经：`docs/research/深查/03-rena-GraphRAG后端设计.md` §4.1（CSR 布局）
//! / §5.1（幂迭代）/ §6.1（边界 case）/ §2.3（HippoRAG 参数基线）/ §2.5
//! （LAGraph 工业参照）。**分层裁决（ADR-AO2 台账落档）**：PPR 算子实现在
//! rena-sparql 内（与批 AD/AH knn 先例同型——纯算法进查询引擎，rena-oag 不
//! 进查询路径，避免 sparql→oag 依赖反向）；本模块同时导出图内容级单源
//! `ppr_over_graph_content` 供 rena-oag 库级封装（`personalized_pagerank`）
//! 复用——算法单源，两侧零漂移（批 AK `build_hnsw_over_graph_content`
//! 同构先例）。深查 03 §10.1 的 propfn.rs 胶水（注册表式 property function
//! 扩展点）归后续批——v2 直入引擎算子。
//!
//! 语法（批 AD/AH 参数形态同族——宾语字面量自含）：
//! `?node rena:ppr "seed1,seed2,...|damping"`
//! —— 逗号分隔种子 IRI + 竖线 damping 浮点（缺省 0.5，HippoRAG 基线
//! 〔`HippoRAG.py` L1572-1612，非教科书 0.85——GraphRAG 检索要的是种子
//! 附近的局部扩散〕）。
//!
//! 算法（深查 §5.1 / LAGr_PageRank.c 结构对照）：
//! - **查询期物化** CSR 精神邻接（v2 无常驻缓存——深查 §4.1 选项 A 裁决，
//!   常驻缓存 + MVCC 版本失效 = PoC 2 归 v3 §10.3）：扫描目标图全部
//!   s→p→o 边构建**无向化**（both 方向，HippoRAG `directed=False`）邻接；
//!   自环剔除（深查 §6.1，GraphRAG cluster_graph.py 同策）；边权恒 1.0
//!   （quoted triple `:weight` 边权面归 v3）——多谓词重边 = 重复邻接项
//!   （多重边自然加权，文档化语义）；
//! - **幂迭代**：damping 缺省 0.5 / tol 1e-4 / itermax 100 硬上限
//!   （终止性双保险：damping<1 数学收敛 + itermax 工程兜底）；
//!   dangling 节点（无出邻）质量**均匀回补**（LAGraph 方式
//!   `teleport += damping/n × Σr_sink`，深查 §5.1 钉版）；
//! - **种子**：等权（多种子逐种子权重 = 深查 collection 语法形态，归后续
//!   批）；图中不存在的种子防御性跳过（HippoRAG `reset_prob` NaN/负清洗
//!   同策，深查 §2.3-3）；全部种子不存在 → 空解（非 error——SPARQL 算子
//!   零行语义，深查 §6.1「空图/种子不存在」行）；
//! - **输出**：分数归一化（Σ=1）后 score>0 节点按分数**降序**（与 knn
//!   距离升序口径相反——PPR 分数越大越相关，ADR-AO2 写明）；
//! - **确定性**：单线程 + 邻接按首见序遍历（浮点求和顺序固定）。

use crate::algebra::GraphName;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::Graph;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct FxHasher(u64);

impl FxHasher {
    const K: u64 = 0x517cc1b727220a95;

    #[inline]
    fn add_word(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.add_word(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        for &b in chunks.remainder() {
            self.add_word(b as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_word(i as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

/// 批 AO（ADR-AO2）：rena:ppr 属性函数谓语（PPR 原语——深查 03 §10.2 v2
/// 骨架件 2）；宾语 = 字面量 "seed1,seed2,...|damping"
pub const RENA_PPR: &str = "https://rena.dev/fn#ppr";
/// 批 AO：PPR 输出 score 变量名（归一分，降序）——宾语位参数字面量形态下
/// score 无独立变量位，约定输出名（与批 AD/AH ?rena_score 同名同口径）
pub const RENA_PPR_SCORE_VAR: &str = "rena_score";
/// 批 AO：damping 缺省 0.5（HippoRAG 基线——软 2 跳局部扩散，深查 §2.3-1）
pub const PPR_DEFAULT_DAMPING: f64 = 0.5;
/// 批 AO：收敛阈值（L1 范数，LAGraph `tol = 1e-4` 同值）
const PPR_TOL: f64 = 1e-4;
/// 批 AO：迭代轮数硬上限（LAGraph `itermax = 100` 同值——终止性工程兜底）
const PPR_ITERMAX: usize = 100;

/// 参数字面量 "seed1,seed2,...|damping|pred1,pred2" 解析（批 AH parse_knn_ann_arg
/// 同族；批 BA ADR-BA1 第三段白名单扩展）——种子段 = 逗号分隔非空 IRI 串（trim 后）；
/// damping 段可缺省（= PPR_DEFAULT_DAMPING），须 ∈ (0,1)（0/1 皆拒：0 无传播、
/// 1 不收敛）；**第三段谓语白名单可缺省**（None = 全谓语现状逐字不变；Some =
/// 逗号分隔非空 IRI，空段/坏词法整体拒绝）；超三段 / 种子空 → None
/// （fail-closed 零行）
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PprSeedSpec {
    Iris(Vec<String>),
    Var(String),
}

/// 参数字面量 `"seed1,seed2,...|damping|pred1,pred2"` 或 `"?seedVar|damping|pred1,pred2"` 解析
pub(crate) fn parse_ppr_arg_spec(lex: &str) -> Option<(PprSeedSpec, f64, Option<Vec<String>>)> {
    let mut it = lex.split('|');
    let seeds_s = it.next()?;
    let damping_s = it.next();
    let preds_s = it.next();
    if it.next().is_some() {
        return None; // 超三段拒绝
    }
    let damping = match damping_s {
        Some(s) => {
            let d: f64 = s.trim().parse().ok()?;
            if !d.is_finite() || d <= 0.0 || d >= 1.0 {
                return None;
            }
            d
        }
        None => PPR_DEFAULT_DAMPING,
    };
    let preds = match preds_s {
        None => None,
        Some(s) if s.trim().is_empty() => None,
        Some(s) => {
            let mut v = Vec::new();
            for p in s.split(',') {
                let p = p.trim();
                if p.is_empty() {
                    return None;
                }
                v.push(p.to_string());
            }
            Some(v)
        }
    };
    let trimmed_seeds = seeds_s.trim();
    if let Some(rest) = trimmed_seeds.strip_prefix('?') {
        let var = rest.trim();
        if var.is_empty() || !var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        return Some((PprSeedSpec::Var(var.to_string()), damping, preds));
    }
    let mut seeds = Vec::new();
    for s in seeds_s.split(',') {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        seeds.push(s.to_string());
    }
    if seeds.is_empty() {
        return None;
    }
    Some((PprSeedSpec::Iris(seeds), damping, preds))
}

/// 节点 intern（首见序分配 NodeId；邻接表同步扩容）
fn intern(
    t: &Term,
    ids: &mut HashMap<Term, usize>,
    nodes: &mut Vec<Term>,
    adj: &mut Vec<Vec<usize>>,
) -> usize {
    if let Some(&i) = ids.get(t) {
        return i;
    }
    let i = nodes.len();
    ids.insert(t.clone(), i);
    nodes.push(t.clone());
    adj.push(Vec::new());
    i
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

fn valid_damping(damping: f64) -> bool {
    damping.is_finite() && damping > 0.0 && damping < 1.0
}

fn node_allowed_masked(
    term: &Term,
    allow_node: Option<&dyn Fn(&Term) -> bool>,
    skip_literals: bool,
) -> bool {
    if skip_literals && matches!(term, Term::Literal(_)) {
        return false;
    }
    allow_node.is_none_or(|f| f(term))
}

fn quad_allowed_masked(
    quad: &Quad,
    preds: Option<&HashSet<NamedNode>>,
    allow_quad: Option<&dyn Fn(&Quad) -> bool>,
    allow_node: Option<&dyn Fn(&Term) -> bool>,
    skip_literals: bool,
) -> bool {
    if let Some(set) = preds {
        if !set.contains(&quad.p) {
            return false;
        }
    }
    if skip_literals && (matches!(quad.s, Term::Literal(_)) || matches!(quad.o, Term::Literal(_))) {
        return false;
    }
    if !allow_quad.is_none_or(|f| f(quad)) {
        return false;
    }
    allow_node.is_none_or(|f| f(&quad.s) && f(&quad.o))
}

fn power_iterate_and_rank(
    nodes: &[Term],
    adj: &[Vec<usize>],
    seed_ids: &[usize],
    damping: f64,
    cancel: Option<&AtomicBool>,
) -> Vec<(Term, f64)> {
    power_iterate_and_rank_with(nodes, |i| adj[i].as_slice(), seed_ids, damping, cancel)
}

fn power_iterate_and_rank_with<'a, F>(
    nodes: &'a [Term],
    neighbors: F,
    seed_ids: &[usize],
    damping: f64,
    cancel: Option<&AtomicBool>,
) -> Vec<(Term, f64)>
where
    F: Fn(usize) -> &'a [usize],
{
    let n = nodes.len();
    if seed_ids.is_empty() || n == 0 || is_cancelled(cancel) {
        return Vec::new();
    }
    let inv_seeds = 1.0 / seed_ids.len() as f64;
    let teleport = (1.0 - damping) * inv_seeds;
    let mut r = vec![0.0f64; n];
    for &i in seed_ids {
        r[i] = inv_seeds;
    }
    let mut r_next = vec![0.0f64; n];
    for _ in 0..PPR_ITERMAX {
        if is_cancelled(cancel) {
            return Vec::new();
        }
        r_next.fill(0.0);
        for &s in seed_ids {
            r_next[s] = teleport;
        }
        let mut dangling = 0.0f64;
        for (i, &ri) in r.iter().enumerate() {
            if ri == 0.0 {
                continue;
            }
            let out = neighbors(i);
            if out.is_empty() {
                dangling += ri;
                continue;
            }
            let share = damping * ri / out.len() as f64;
            for &j in out {
                r_next[j] += share;
            }
        }
        if dangling > 0.0 {
            let back = damping * dangling / n as f64;
            for v in &mut r_next {
                *v += back;
            }
        }
        let diff: f64 = r_next
            .iter()
            .zip(r.iter())
            .map(|(a, b)| (a - b).abs())
            .sum();
        std::mem::swap(&mut r, &mut r_next);
        if diff < PPR_TOL {
            break;
        }
    }
    if is_cancelled(cancel) {
        return Vec::new();
    }
    let sum: f64 = r.iter().sum();
    if sum <= 0.0 {
        return Vec::new();
    }
    let mut ranked: Vec<(usize, f64)> = r
        .iter()
        .enumerate()
        .filter(|(_, s)| **s > 0.0)
        .map(|(i, s)| (i, s / sum))
        .collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    ranked
        .into_iter()
        .map(|(i, s)| (nodes[i].clone(), s))
        .collect()
}

/// PPR 核心（算法单源）：quads 流 → 无向化邻接 → 幂迭代 → (节点, 归一分)
/// 降序。damping 非法（∉ (0,1)）→ 空解 fail-closed。`preds`（批 BA ADR-BA1）
/// = 谓语白名单——Some 时只吃谓语 ∈ 白名单的边（结构性过滤——批 AW F1 字面量
/// 稀释缓解）；None = 全谓语（现状逐字不变）。
///
/// 深查 §4.1 布局精神：v2 PoC 用 `Vec<Vec<usize>>` 邻接（SpMV 渐进复杂度
/// 同为 O(n+m)；紧凑 CSR offsets/targets 布局归性能轮）。种子为 IRI 串
/// （v2 无逐种子权重形态——等权 1/|有效种子|）。
pub(crate) fn ppr_core<I: IntoIterator<Item = Quad>>(
    quads: I,
    seeds: &[String],
    damping: f64,
    preds: Option<&[String]>,
) -> Vec<(Term, f64)> {
    if !valid_damping(damping) {
        return Vec::new();
    }
    let pred_set: Option<HashSet<&str>> = preds.map(|ps| ps.iter().map(|s| s.as_str()).collect());
    // ① 邻接物化（无向化 both + 自环剔除；重边保留 = 多重边自然加权）。
    // 自环 = 剔**边**不剔**节点**（intern 先行——自环-only 节点仍在节点集，
    // 深查 §6.1「种子即全部」形态可达：dangling 种子经均匀回补保持非零分）
    let mut ids = HashMap::new();
    let mut nodes: Vec<Term> = Vec::new();
    let mut adj: Vec<Vec<usize>> = Vec::new();
    for q in quads {
        // 批 BA：谓语白名单过滤（结构性——白名单外边不入邻接/节点集）
        if let Some(set) = &pred_set {
            if !set.contains(q.p.0.as_str()) {
                continue;
            }
        }
        let si = intern(&q.s, &mut ids, &mut nodes, &mut adj);
        let oi = intern(&q.o, &mut ids, &mut nodes, &mut adj);
        if si == oi {
            continue; // 自环边剔除（深查 §6.1——节点已入集）
        }
        adj[si].push(oi);
        adj[oi].push(si);
    }
    // ② 种子向量（图中不存在的种子防御性跳过；全不存在 → 空解非 error）
    let seed_ids: Vec<usize> = seeds
        .iter()
        .filter_map(|s| {
            ids.get(&Term::NamedNode(NamedNode::new(s.clone())))
                .copied()
        })
        .collect();
    power_iterate_and_rank(&nodes, &adj, &seed_ids, damping, None)
}

/// Mask-First PPR 核心（DEC-010 / RENA-SPQ-NEW-01）：
/// 在 `intern` 之前执行 `cancel`、`preds`、`skip_literals`、`allow_quad` 与
/// `allow_node` 过滤（校验 `q.s`、`q.o` 及 `seeds`），确保被掩码节点绝不进入
/// `nodes`/`n`、绝不污染 `dangling / n`，得分精确为 `0.0`（不在返回结果中）。
/// 内部使用 `BTreeMap` 与确定性邻接排序，保证乱序输入 `Quad` 下结果完全一致。
#[allow(clippy::too_many_arguments)]
pub fn ppr_core_masked<I>(
    quads: I,
    seeds: &[Term],
    damping: f64,
    preds: Option<&HashSet<NamedNode>>,
    allow_quad: Option<&dyn Fn(&Quad) -> bool>,
    allow_node: Option<&dyn Fn(&Term) -> bool>,
    skip_literals: bool,
    cancel: Option<&AtomicBool>,
) -> Vec<(Term, f64)>
where
    I: IntoIterator<Item = Quad>,
{
    if is_cancelled(cancel) || !valid_damping(damping) {
        return Vec::new();
    }
    let allowed_seeds: BTreeSet<Term> = seeds
        .iter()
        .filter(|seed| node_allowed_masked(seed, allow_node, skip_literals))
        .cloned()
        .collect();
    if allowed_seeds.is_empty() {
        return Vec::new();
    }

    // 所有过滤必须在任何节点入图集之前完成，杜绝被掩码节点污染 n 或 dangling/n
    let quads_iter = quads.into_iter();
    let (low_hint, _) = quads_iter.size_hint();
    let node_cap = (low_hint / 2).min(65_536);
    let mut raw_ids: HashMap<Term, usize, BuildHasherDefault<FxHasher>> =
        HashMap::with_capacity_and_hasher(node_cap, BuildHasherDefault::default());
    let mut raw_nodes: Vec<Option<Term>> = Vec::with_capacity(node_cap);
    let mut raw_deg: Vec<usize> = Vec::with_capacity(node_cap);
    let mut raw_edges: Vec<(usize, usize)> = Vec::with_capacity(low_hint);
    for q in quads_iter {
        if is_cancelled(cancel) {
            return Vec::new();
        }
        if !quad_allowed_masked(&q, preds, allow_quad, allow_node, skip_literals) {
            continue;
        }
        let self_loop = q.s == q.o;
        let sid = if let Some(&id) = raw_ids.get(&q.s) {
            id
        } else {
            let id = raw_nodes.len();
            raw_nodes.push(Some(q.s.clone()));
            raw_deg.push(0);
            raw_ids.insert(q.s, id);
            id
        };
        if self_loop {
            continue;
        }
        let oid = if let Some(&id) = raw_ids.get(&q.o) {
            id
        } else {
            let id = raw_nodes.len();
            raw_nodes.push(Some(q.o.clone()));
            raw_deg.push(0);
            raw_ids.insert(q.o, id);
            id
        };
        raw_edges.push((sid, oid));
        raw_deg[sid] += 1;
        raw_deg[oid] += 1;
    }
    if is_cancelled(cancel) || raw_nodes.is_empty() {
        return Vec::new();
    }

    let n = raw_nodes.len();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_unstable_by(|&a, &b| {
        let ta = raw_nodes[a].as_ref().expect("node present");
        let tb = raw_nodes[b].as_ref().expect("node present");
        ta.cmp(tb)
    });
    let mut remap = vec![0usize; n];
    let mut nodes: Vec<Term> = Vec::with_capacity(n);
    let mut offsets: Vec<usize> = Vec::with_capacity(n + 1);
    offsets.push(0);
    for (sorted_idx, &raw_idx) in order.iter().enumerate() {
        remap[raw_idx] = sorted_idx;
        nodes.push(raw_nodes[raw_idx].take().expect("unique index"));
        offsets.push(offsets[sorted_idx] + raw_deg[raw_idx]);
    }
    let mut cursor = offsets[..n].to_vec();
    let mut targets = vec![0usize; offsets[n]];
    for &(u_raw, v_raw) in &raw_edges {
        let u = remap[u_raw];
        let v = remap[v_raw];
        let cu = cursor[u];
        targets[cu] = v;
        cursor[u] = cu + 1;
        let cv = cursor[v];
        targets[cv] = u;
        cursor[v] = cv + 1;
    }
    for i in 0..n {
        targets[offsets[i]..offsets[i + 1]].sort_unstable();
    }

    let seed_ids: Vec<usize> = allowed_seeds
        .iter()
        .filter_map(|seed| raw_ids.get(seed).map(|&raw_idx| remap[raw_idx]))
        .collect();
    power_iterate_and_rank_with(
        &nodes,
        |i| &targets[offsets[i]..offsets[i + 1]],
        &seed_ids,
        damping,
        cancel,
    )
}

/// **图内容级** PPR 单源（批 AK `build_hnsw_over_graph_content` 同构先例）：
/// 消费方 = ① PprScan 算子内建路径（无显式数据集/非 union 视图的默认图，
/// 或 FROM NAMED 可达命名图——图内容与查询视图一致面）；② rena-oag
/// `personalized_pagerank` 库级封装（应用层直调）。图变量/枚举上下文 =
/// 空解（同批 AD/AH fail-closed 口径）。`preds`（批 BA ADR-BA1）= 谓语
/// 白名单（None = 全谓语现状；单源透传两侧零漂移）。
pub fn ppr_over_graph_content<G: Graph>(
    graph: &G,
    target: &GraphName,
    seeds: &[String],
    damping: f64,
    preds: Option<&[String]>,
) -> Vec<(Term, f64)> {
    match target {
        GraphName::Default => ppr_core(graph.quads(None, None, None), seeds, damping, preds),
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => ppr_core(
            graph.quads_in_graph(gn, None, None, None),
            seeds,
            damping,
            preds,
        ),
        GraphName::Variable(_) | GraphName::Enumerate { .. } => Vec::new(),
    }
}

/// **图内容级** Mask-First PPR 单源（DEC-010 / RENA-SPQ-NEW-01）：
/// 透传 `ppr_core_masked` 掩码、字面量开关与协作取消门控；`GraphName::Variable`
/// 与 `Enumerate` 上下文按同口径 fail-closed 返回空。
#[allow(clippy::too_many_arguments)]
pub fn ppr_over_graph_content_masked<G: Graph>(
    graph: &G,
    target: &GraphName,
    seeds: &[Term],
    damping: f64,
    preds: Option<&HashSet<NamedNode>>,
    allow_quad: Option<&dyn Fn(&Quad) -> bool>,
    allow_node: Option<&dyn Fn(&Term) -> bool>,
    skip_literals: bool,
    cancel: Option<&AtomicBool>,
) -> Vec<(Term, f64)> {
    if is_cancelled(cancel) {
        return Vec::new();
    }
    match target {
        GraphName::Default => ppr_core_masked(
            graph.quads(None, None, None),
            seeds,
            damping,
            preds,
            allow_quad,
            allow_node,
            skip_literals,
            cancel,
        ),
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => ppr_core_masked(
            graph.quads_in_graph(gn, None, None, None),
            seeds,
            damping,
            preds,
            allow_quad,
            allow_node,
            skip_literals,
            cancel,
        ),
        GraphName::Variable(_) | GraphName::Enumerate { .. } => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_iterate_respects_cancel_flag() {
        let nodes = vec![
            Term::NamedNode(NamedNode::new("urn:a")),
            Term::NamedNode(NamedNode::new("urn:b")),
        ];
        let adj = vec![vec![1], vec![0]];
        let cancel = AtomicBool::new(true);
        assert!(power_iterate_and_rank(&nodes, &adj, &[0], 0.5, Some(&cancel)).is_empty());
    }
}
