//! Property Path v1 执行（批 D T6，ADR-D8：sequence/inverse/optional/alternation，BFS 防环，无 IFA）
//!
//! 求值策略：把 `PathExpr` 求值为可达 `(start, end)` 对序列，再按 subject/object 模式过滤绑定。
//! - 定长路径（iri/sequence/inverse/alternation）保持多重集语义
//!   （SPARQL 1.1 §18.5：定长路径允许多路由重复行——pp11/pp31 覆盖）；
//! - ALP 任意长路径（`*`/`+`/`?`）端点去重（规范要求的 unique endpoints——pp28a 覆盖）；
//! - `p*`/`p+` 用不动点传递闭包（frontier 逐轮扩展 + 已见集合防环——自环 `:a :p :a`
//!   不会死循环）；**批 L T4（Debt #35②，ADR-L3）锚定 BFS**：主/宾语位 IRI 常数
//!   提取为锚下推 eval_path——锚定 p+ /p* 从锚点 BFS（inner=Iri 时经索引点查逐跳
//!   取邻接，零全图物化；非 Iri 内层退化为全量求值 + 邻接表 BFS），双自由形态保持
//!   frontier fixpoint（语义逐字等价：端点去重/零跳自反/多重集约定不变）；
//! - `p?`/`p*` 的零跳自反对 nodes(G) ∪ 查询锚定常数闭合（空图上常数端点自连——
//!   W3C zero_or_*_set 套件覆盖）；
//! - GRAPH 子句：命名图经 `quads_in_graph` 求值；图变量枚举全部命名图并绑定图变量
//!   （pp07/pp34/pp35 覆盖）；
//! - IFA 递归遍历是批 B 能力，v1 不调用（ADR-D8）；稠密图上 BFS 可能爆炸，性能留 v2。

use crate::algebra::GraphName;
use crate::ast::{PathExpr, TermPat};
use crate::error::ExprError;
use crate::exec::physical::{ExecCtx, WallInstant};
use crate::exec::Bindings;
use rena_rdf::term::{NamedNode, Term};
use rena_storage::Graph;
use std::collections::{BTreeSet, HashMap};

/// 图选择器：路径求值的读视图（默认图 / 单一命名图）
enum GraphSel<'a> {
    Default,
    Named(&'a NamedNode),
}

/// 锚定（批 L T4，ADR-L3）：run_on 从主/宾语位 `TermPat::Iri` 提取的点查锚。
/// Literal/BlankNode 形态**不提取**（保持全量求值 + bind_term 过滤的现状语义——
/// bind_term 对 Literal/BlankNode 按常量匹配，锚提取会改变该判定面，R8 防线）。
/// 穿透白名单：Iri（点查下推）/ Inverse（换向）/ OneOrMore / ZeroOrMore（BFS）；
/// Sequence 归 T5；Negated 归批 Q2 T4（ADR-Q2-4 剖析裁决穿透）；Alternative/
/// ZeroOrOne 保守不穿透（评审 M-4）
enum Anchor {
    None,
    Start(Term),
    End(Term),
    Both(Term, Term),
}

impl Anchor {
    /// Inverse 换向：Start↔End（Both 两端互换）
    fn swapped(&self) -> Anchor {
        match self {
            Anchor::None => Anchor::None,
            Anchor::Start(a) => Anchor::End(a.clone()),
            Anchor::End(b) => Anchor::Start(b.clone()),
            Anchor::Both(a, b) => Anchor::Both(b.clone(), a.clone()),
        }
    }
}

/// 路径扫描：求值 path 得 (start, end) 对序列，按 subject/object 模式过滤 + 绑定。
/// 图变量形式枚举全部命名图，逐图求值并绑定图变量。
pub fn execute_path<G: Graph>(
    subject: &TermPat,
    path: &PathExpr,
    object: &TermPat,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    // 批 L T3：Result 化（传递闭包墙钟检查点传播，Debt #59② ADR-L2）
    match graph {
        GraphName::Default => run_on(subject, path, object, &GraphSel::Default, ctx, None),
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            run_on(subject, path, object, &GraphSel::Named(gn), ctx, None)
        }
        GraphName::Variable(gvar) => {
            let mut rows = Vec::new();
            // 批 J T3：显式数据集（FROM NAMED）下只枚举数据集命名图；
            // 无显式数据集 → 存储全部命名图（既有语义）
            for gn in ctx.dataset_named_graphs() {
                rows.extend(run_on(
                    subject,
                    path,
                    object,
                    &GraphSel::Named(gn),
                    ctx,
                    Some((gvar.0.as_str(), gn)),
                )?);
            }
            Ok(rows)
        }
        GraphName::Enumerate { backfill } => {
            // 子查询作用域枚举（批 J T5 M-4 + 评审 M-1，与 execute_scan 同口径）：
            // 逐图扫描但不绑定图变量——图变量已被子查询投影裁剪，内层为自由变量；
            // 图身份经隐藏变量携带（backfill 回填源，M-1），GRAPH 边界
            // （BackfillGraphVar）回填到外层 ?g
            let mut rows = Vec::new();
            for gn in ctx.dataset_named_graphs() {
                rows.extend(run_on(
                    subject,
                    path,
                    object,
                    &GraphSel::Named(gn),
                    ctx,
                    backfill.as_ref().map(|h| (h.0.as_str(), gn)),
                )?);
            }
            Ok(rows)
        }
    }
}

/// 单图求值 + 绑定（graph_bind 为图变量绑定时逐图调用）
fn run_on<G: Graph>(
    subject: &TermPat,
    path: &PathExpr,
    object: &TermPat,
    sel: &GraphSel,
    ctx: &ExecCtx<'_, G>,
    graph_bind: Option<(&str, &NamedNode)>,
) -> Result<Vec<Bindings>, ExprError> {
    // 批 L T4（ADR-L3）：主/宾语位 IRI 常数提取为锚下推（仅 Iri 形态；
    // Literal/BlankNode 不提取——bind_term 常量匹配语义保持现状，R8）
    let anchor = match (subject, object) {
        (TermPat::Iri(si), TermPat::Iri(oi)) => Anchor::Both(
            Term::NamedNode(NamedNode::new(si.clone())),
            Term::NamedNode(NamedNode::new(oi.clone())),
        ),
        (TermPat::Iri(si), _) => Anchor::Start(Term::NamedNode(NamedNode::new(si.clone()))),
        (_, TermPat::Iri(oi)) => Anchor::End(Term::NamedNode(NamedNode::new(oi.clone()))),
        _ => Anchor::None,
    };
    let mut pairs = eval_path(path, sel, ctx, &anchor)?;
    // 零跳锚定常数自连：nodes(G) 之外的查询端点常数在空图/未出现时也自连
    // （W3C zero_or_*_set 套件：`?s :p* :o` / `:s :p* ?o` 空数据集返回常数端点）。
    // 批 L T4 双审修复（A 审 I-1）：注入条件透视 Inverse 链——`^:p*` 解析为
    // Inverse(ZeroOrMore)，锚定穿透后 BFS 不产零跳自连对、顶层形态判定又不认
    // Inverse 包裹 → 静默丢 (a,a) 行（红步实证：:a ^:p* ?o 丢 a）。自连对
    // 换向不变（(t,t) 逆置仍 (t,t)），透视语义安全；顺带清偿既有规范 gap：
    // 缺席常数 ^:p* 自连旧版即缺（注入同样不触发）——zero_or_*_set 语义补齐
    if is_zero_capable(path) {
        for pat in [subject, object] {
            if let TermPat::Iri(i) = pat {
                let t = Term::NamedNode(NamedNode::new(i.clone()));
                if !pairs.contains(&(t.clone(), t.clone())) {
                    pairs.push((t.clone(), t));
                }
            }
        }
    }
    let mut rows = Vec::new();
    for (s, o) in pairs {
        let mut row: Bindings = HashMap::new();
        if let Some((var, gn)) = graph_bind {
            row.insert(var.to_string(), Term::NamedNode(gn.clone()));
        }
        // subject/object 同变量时要求两端 Term 相等（bind_term 查重一致性）
        if !bind_term(subject, &s, &mut row) {
            continue;
        }
        if !bind_term(object, &o, &mut row) {
            continue;
        }
        rows.push(row);
    }
    Ok(rows)
}

/// 零跳能力判定（批 L T4 双审修复，A 审 I-1）：ZeroOrOne/ZeroOrMore 本征支持
/// 零跳自连；**Inverse 链透视**——`^:p*` 解析为 Inverse(ZeroOrMore)，自连对
/// (t,t) 换向不变，透视语义安全（修复前：锚定穿透 Inverse 后 BFS 不产零跳对 +
/// 顶层注入不认 Inverse 包裹 → 静默丢行，SPQ-106 I-1 回归锁）
fn is_zero_capable(path: &PathExpr) -> bool {
    match path {
        PathExpr::ZeroOrOne(_) | PathExpr::ZeroOrMore(_) => true,
        PathExpr::Inverse(inner) => is_zero_capable(inner),
        _ => false,
    }
}

/// 求值 PathExpr 为图上的 (start, end) 对序列（定长保多重集；闭包去重）。
/// 批 L T4：anchor 下推（白名单：Iri/Inverse/OneOrMore/ZeroOrMore；Sequence 归 T5；
/// Alternative/Negated/ZeroOrOne 保守不穿透——不穿透只损失性能，语义等价）
fn eval_path<G: Graph>(
    path: &PathExpr,
    sel: &GraphSel,
    ctx: &ExecCtx<'_, G>,
    anchor: &Anchor,
) -> Result<Vec<(Term, Term)>, ExprError> {
    Ok(match path {
        // 单步：所有 (s, o) 使 s iri o 成立；批 L T4：锚下推为点查
        // （T2 索引面后 s/o 绑定即 O(log n) 前缀扫描，集合语义与全扫后过滤等价）
        PathExpr::Iri(iri) => {
            let (qa, qb) = match anchor {
                Anchor::Start(a) => (Some(a), None),
                Anchor::End(b) => (None, Some(b)),
                Anchor::Both(a, b) => (Some(a), Some(b)),
                Anchor::None => (None, None),
            };
            quads_of(sel, ctx, qa, Some(&NamedNode::new(iri.clone())), qb)
                .into_iter()
                .map(|q| (q.s, q.o))
                .collect()
        }
        // 序列：左端 end 连接右端 start（多重集：多路由各行保留）。
        // 批 L T5（Debt #35③）：① 锚穿透——Sequence 的 start 锚 = 左支 start、
        // end 锚 = 右支 end（左支先收窄，右侧 Iri 经 T4 点查下推）；
        // ② Start/Both 锚 + 右支 Iri → 锚定步行：逐左行 end 点查（T2 索引
        // O(log n)/跳，零右支全扫）；③ 其余形态分桶连接——左对集按 le 建
        // HashMap 桶、右对集按 rs 查桶，O(L+R) 代 O(L×R) 笛卡尔。
        // 多重集语义逐字保持：分桶不去重、步行逐左行产行（钻石双路由 = 2 行锚）
        PathExpr::Sequence(a, b) => {
            let (anchor_a, anchor_b) = match anchor {
                Anchor::Start(s0) => (Anchor::Start(s0.clone()), Anchor::None),
                Anchor::End(e) => (Anchor::None, Anchor::End(e.clone())),
                Anchor::Both(s0, e) => (Anchor::Start(s0.clone()), Anchor::End(e.clone())),
                Anchor::None => (Anchor::None, Anchor::None),
            };
            let left = eval_path(a, sel, ctx, &anchor_a)?;
            // 锚定步行：Start/Both 锚 + 右支 Iri → 逐左行 end 点查
            if matches!(anchor, Anchor::Start(_) | Anchor::Both(..)) {
                if let PathExpr::Iri(iri) = b.as_ref() {
                    let pred = NamedNode::new(iri.clone());
                    let mut out = Vec::new();
                    for (ls, le) in &left {
                        let qb = match &anchor_b {
                            Anchor::End(e) => Some(e),
                            _ => None,
                        };
                        for q in quads_of(sel, ctx, Some(le), Some(&pred), qb) {
                            out.push((ls.clone(), q.o));
                        }
                    }
                    return Ok(out);
                }
            }
            let right = eval_path(b, sel, ctx, &anchor_b)?;
            // 分桶连接：左按 le 建桶（保多路由重复行），右按 rs 查桶（语言标签大小写无关归一化）
            let mut bucket: std::collections::HashMap<Term, Vec<&Term>> =
                std::collections::HashMap::new();
            for (ls, le) in &left {
                bucket
                    .entry(super::physical::canonical_term_for_key(le))
                    .or_default()
                    .push(ls);
            }
            let mut out = Vec::new();
            for (rs, re) in &right {
                if let Some(lss) = bucket.get(&super::physical::canonical_term_for_key(rs)) {
                    for ls in lss {
                        out.push(((*ls).clone(), re.clone()));
                    }
                }
            }
            out
        }
        // 逆向：交换 start/end；批 L T4：锚换向穿透（Start↔End）
        PathExpr::Inverse(inner) => eval_path(inner, sel, ctx, &anchor.swapped())?
            .into_iter()
            .map(|(s, o)| (o, s))
            .collect(),
        // 零或一跳：ALP 任意长路径语义——端点去重（一跳多路由 + 零跳自反并入集合，
        // pp28a 覆盖；与定长 sequence/alternation 的多重集语义不同）。
        // 一跳形态成本低，锚保守不穿透（评审 M-4 白名单外）
        PathExpr::ZeroOrOne(inner) => {
            let mut out: BTreeSet<(Term, Term)> = eval_path(inner, sel, ctx, &Anchor::None)?
                .into_iter()
                .collect();
            out.extend(zero_pairs(sel, ctx));
            out.into_iter().collect()
        }
        // 零或多跳：零跳自反 + 传递闭包（任意长路径端点去重）。
        // 批 L T4：锚定 → BFS；**批 L T5 双审修复（A 审 C-1）：锚定臂补锚点自连对**——
        // 零跳自反对在嵌套位（Sequence 内）是**内部连接键**（(le,le) 零对与左支
        // (ls,le) 连接产行），run_on 注入只认顶层形态救不回嵌套缺失 → 静默缺行
        // （红步实证：`?s :p/:q* :e` 丢 (a,e)）。等价性论证：锚链必终于顶层 IRI
        // 常数、经 run_on bind_term 过滤后仅两锚点自连对可影响最终行集（中间节点
        // 零对产出行的 s/o 不等于锚必被滤除）；锚不在 nodes(G) 时自连对无邻接可连
        // 无害；顶层形态与 run_on 注入 contains 防重。双自由 → 现状 fixpoint +
        // zero_pairs 全量闭合
        PathExpr::ZeroOrMore(inner) => match anchor {
            Anchor::None => {
                let base: BTreeSet<(Term, Term)> = eval_path(inner, sel, ctx, &Anchor::None)?
                    .into_iter()
                    .collect();
                let mut out = transitive_closure(&base, ctx)?;
                out.extend(zero_pairs(sel, ctx));
                out.into_iter().collect()
            }
            _ => {
                let mut out = anchored_closure(inner, anchor, sel, ctx)?;
                match anchor {
                    Anchor::Start(a) => {
                        out.insert((a.clone(), a.clone()));
                    }
                    Anchor::End(b) => {
                        out.insert((b.clone(), b.clone()));
                    }
                    Anchor::Both(a, b) => {
                        if a == b {
                            out.insert((a.clone(), a.clone()));
                        }
                    }
                    Anchor::None => unreachable!("None 臂上行已返（批 L T5 C-1 修复）"),
                }
                out.into_iter().collect()
            }
        },
        // 一或多跳：传递闭包（含基础一跳；端点去重）。批 L T4：锚定 → BFS
        PathExpr::OneOrMore(inner) => match anchor {
            Anchor::None => {
                let base: BTreeSet<(Term, Term)> = eval_path(inner, sel, ctx, &Anchor::None)?
                    .into_iter()
                    .collect();
                transitive_closure(&base, ctx)?.into_iter().collect()
            }
            _ => anchored_closure(inner, anchor, sel, ctx)?
                .into_iter()
                .collect(),
        },
        // 二选一：两侧拼接（多重集：两侧同路由各行保留）。锚保守不穿透（评审 M-4）
        PathExpr::Alternative(a, b) => {
            let mut out = eval_path(a, sel, ctx, &Anchor::None)?;
            out.extend(eval_path(b, sel, ctx, &Anchor::None)?);
            out
        }
        // 否定属性集（批 J T3，SPARQL §18.5.1 eval(NPS(S)) + §18.2.2.4 翻译表）：
        // 全直向 `!(d1|...)` → NPS(direct)：原方向 (s,o)，p ∉ direct；
        // 全逆向 `!(^i1|...)` → inv(NPS(inverse))：逆方向 (o,s)，p ∉ inverse；
        // 混合 `!(d|^i)` → alt(NPS(direct), inv(NPS(inverse)))：两侧独立并集——
        // 直向排除只挡原方向、逆向排除只挡逆方向（nps_direct_and_inverse 锚）。
        // 批 Q2 T4（ADR-Q2-4，Debt #54 清偿）：**锚穿透**——锚定形态按锚收窄
        // 扫描（Start→直向 s=锚/逆向 o=锚；End 对偶；Both 双绑），不再恒全谓词
        // 扫描（1M 档 NPS s 绑定 615ms→点查段，剖析矩阵裁决钉档）；全自由保持
        // 全扫描（结果集即全图减去排除集，无裁剪面）。
        // NPS 臂保留多重集（与 Iri/Sequence/Alternative 同款约定）；§18.5 集合
        // 语义去重面留 v2——当前套件数据不触发，差分对拍差异备查（T3 审查A 观察登记）。
        PathExpr::Negated { direct, inverse } => {
            let mut out = Vec::new();
            // 直向臂：(s, o) 对，p ∉ direct；锚收窄（Start→s=锚 / End→o=锚）
            let (ds, do_) = match anchor {
                Anchor::Start(a) => (Some(a), None),
                Anchor::End(b) => (None, Some(b)),
                Anchor::Both(a, b) => (Some(a), Some(b)),
                Anchor::None => (None, None),
            };
            if !direct.is_empty() {
                for q in quads_of(sel, ctx, ds, None, do_) {
                    if !direct.contains(&q.p) {
                        out.push((q.s.clone(), q.o.clone()));
                    }
                }
            }
            // 逆向臂：(o, s) 对，p ∉ inverse；锚换向收窄（逆向对的 start = q.o）
            let (is_, io) = match anchor {
                Anchor::Start(a) => (None, Some(a)),
                Anchor::End(b) => (Some(b), None),
                Anchor::Both(a, b) => (Some(b), Some(a)),
                Anchor::None => (None, None),
            };
            if !inverse.is_empty() {
                for q in quads_of(sel, ctx, is_, None, io) {
                    if !inverse.contains(&q.p) {
                        out.push((q.o, q.s));
                    }
                }
            }
            out
        }
    })
}

/// 零跳自反对集合：nodes(G)（图中出现过的全部 RDF 项，SPARQL 1.1 §18.5 ALP 定义）。
/// 查询主/宾语位的锚定常数由 run_on 在调用侧补入（空图上常数端点自连）。
fn zero_pairs<G: Graph>(sel: &GraphSel, ctx: &ExecCtx<'_, G>) -> BTreeSet<(Term, Term)> {
    graph_nodes(sel, ctx)
        .into_iter()
        .map(|n| (n.clone(), n))
        .collect()
}

/// 图选择器读视图：默认图 / 命名图（批 J T3 起统一走 ExecCtx chokepoint）。
/// 批 I T2 同点扩展（绿步骤 checklist 第 1 项实读确认：PathScan 经
/// `GraphName::Default` 分派——execute_path L39 → GraphSel::Default → 本函数）：
/// ctx.union_default 开时默认图选择器读视图 = 默认图 ∪ 全部命名图，
/// 同 (s,p,o) 见前去重；eval_path / graph_nodes / zero_pairs 均经本 chokepoint
/// 取数，一处扩展全链路生效（GRAPH 子句 Named 分支零改动，语义不变）。
/// 批 J T3（ADR-J5）：默认图分支收敛到 `ctx.default_view_quads`（FROM override /
/// union 视图 / 标准默认图三态单一 chokepoint，path 与 BGP 扫描同源）；
/// Named 分支补显式数据集成员判定（FROM NAMED 集外图恒空）。
/// 批 Q2 T7：默认图分派改 `default_view_quads_path`——路径求值（BFS 逐跳/
/// Sequence 逐左行）为同查询内高频重复访问，union 开态恒走查询级缓存视图
/// （Debt #63 G 因子消解面不回摆；BGP 单发 s 绑定扫描的逐图点查路由不影响
/// 本通路，结果集两路由逐字全等）。
fn quads_of<G: Graph>(
    sel: &GraphSel,
    ctx: &ExecCtx<'_, G>,
    s: Option<&Term>,
    p: Option<&NamedNode>,
    o: Option<&Term>,
) -> Vec<rena_rdf::term::Quad> {
    match sel {
        GraphSel::Default => ctx.default_view_quads_path(s, p, o),
        GraphSel::Named(gn) => {
            if !ctx.graph_in_dataset(gn) {
                Vec::new()
            } else {
                ctx.graph.quads_in_graph(gn, s, p, o).collect()
            }
        }
    }
}

/// nodes(G)：图中出现过的全部 RDF 项（主语 + 宾语），零跳自反闭合的定义域
fn graph_nodes<G: Graph>(sel: &GraphSel, ctx: &ExecCtx<'_, G>) -> BTreeSet<Term> {
    let mut nodes = BTreeSet::new();
    for q in quads_of(sel, ctx, None, None, None) {
        nodes.insert(q.s);
        nodes.insert(q.o);
    }
    nodes
}

/// 锚定闭包（批 L T4，ADR-L3）：锚点出发 BFS。inner=Iri 时经 `quads_of` 点查
/// 逐跳取邻接（零全图物化——T2 索引面后每跳 O(log n)；disk 引擎同受益）；
/// 非 Iri 内层退化为全量求值 + 邻接表 BFS（建图一次，替代 frontier×base O(对²)）。
/// 语义不变式（SPQ-106 对拍锁）：p+ = 1+ 跳可达——**起点不预标 visited**，
/// 仅经自环/环回（≥1 跳）才计入自身；产出集合 = transitive_closure 后按锚过滤。
fn anchored_closure<G: Graph>(
    inner: &PathExpr,
    anchor: &Anchor,
    sel: &GraphSel,
    ctx: &ExecCtx<'_, G>,
) -> Result<BTreeSet<(Term, Term)>, ExprError> {
    // Iri 内层：存储点查 BFS
    if let PathExpr::Iri(iri) = inner {
        let pred = NamedNode::new(iri.clone());
        return Ok(match anchor {
            Anchor::Start(a) => bfs_store(sel, ctx, &pred, a, true, None)?
                .into_iter()
                .map(|v| (a.clone(), v))
                .collect(),
            Anchor::End(b) => bfs_store(sel, ctx, &pred, b, false, None)?
                .into_iter()
                .map(|v| (v, b.clone()))
                .collect(),
            Anchor::Both(a, b) => {
                let mut out = BTreeSet::new();
                if bfs_store(sel, ctx, &pred, a, true, Some(b))?.contains(b) {
                    out.insert((a.clone(), b.clone()));
                }
                out
            }
            Anchor::None => unreachable!("锚定闭包仅在锚定形态调用（批 L T4）"),
        });
    }
    // 非 Iri 内层：全量求值 + 邻接表 BFS
    let base: BTreeSet<(Term, Term)> = eval_path(inner, sel, ctx, &Anchor::None)?
        .into_iter()
        .collect();
    let (src, forward, stop) = match anchor {
        Anchor::Start(a) => (a, true, None),
        Anchor::End(b) => (b, false, None),
        Anchor::Both(a, b) => (a, true, Some(b)),
        Anchor::None => unreachable!("锚定闭包仅在锚定形态调用（批 L T4）"),
    };
    // 邻接建图（End 锚建逆向邻接；语言标签大小写无关归一化）
    let mut adj: std::collections::HashMap<Term, Vec<&Term>> = std::collections::HashMap::new();
    for (qs, qo) in &base {
        if forward {
            adj.entry(super::physical::canonical_term_for_key(qs))
                .or_default()
                .push(qo);
        } else {
            adj.entry(super::physical::canonical_term_for_key(qo))
                .or_default()
                .push(qs);
        }
    }
    let mut visited: BTreeSet<Term> = BTreeSet::new();
    let mut frontier: Vec<Term> = vec![src.clone()];
    let mut reached = false;
    while !frontier.is_empty() && !reached {
        if WallInstant::now() > ctx.exec_deadline {
            return Err(ExprError::ResourceLimit(
                "execution wall-clock budget exceeded (debt #59 guard, batch L T3)".to_string(),
            ));
        }
        let mut next = Vec::new();
        for node in &frontier {
            if let Some(outs) = adj.get(&super::physical::canonical_term_for_key(node)) {
                for v in outs {
                    if stop.is_some_and(|t| super::physical::term_same_term(t, v)) {
                        reached = true;
                    }
                    if visited.insert((*v).clone()) {
                        next.push((*v).clone());
                    }
                }
            }
        }
        frontier = next;
    }
    Ok(match anchor {
        Anchor::Start(a) => visited.into_iter().map(|v| (a.clone(), v)).collect(),
        Anchor::End(b) => visited.into_iter().map(|v| (v, b.clone())).collect(),
        Anchor::Both(a, b) => {
            let mut out = BTreeSet::new();
            if reached {
                out.insert((a.clone(), b.clone()));
            }
            out
        }
        Anchor::None => unreachable!(),
    })
}

/// Iri 内层锚定 BFS：quads_of 点查逐跳取邻接（forward=出边（Start/Both 锚），
/// false=入边（End 锚））；stop = Both 锚提前终止目标。每层 frontier 前查墙钟
/// （T3 检查点②口径）。返回可达点集（含 stop 命中与否由调用方判 contains）
fn bfs_store<G: Graph>(
    sel: &GraphSel,
    ctx: &ExecCtx<'_, G>,
    pred: &NamedNode,
    src: &Term,
    forward: bool,
    stop: Option<&Term>,
) -> Result<BTreeSet<Term>, ExprError> {
    let mut visited: BTreeSet<Term> = BTreeSet::new();
    let mut frontier: Vec<Term> = vec![src.clone()];
    let mut reached = false; // stop 命中 → 提前终止（stop=None 时恒 false，跑到底）
    while !frontier.is_empty() && !reached {
        if WallInstant::now() > ctx.exec_deadline {
            return Err(ExprError::ResourceLimit(
                "execution wall-clock budget exceeded (debt #59 guard, batch L T3)".to_string(),
            ));
        }
        let mut next = Vec::new();
        for node in &frontier {
            let (qa, qb) = if forward {
                (Some(node), None)
            } else {
                (None, Some(node))
            };
            for q in quads_of(sel, ctx, qa, Some(pred), qb) {
                let v = if forward { q.o } else { q.s };
                if stop.is_some_and(|t| *t == v) {
                    reached = true;
                }
                if visited.insert(v.clone()) {
                    next.push(v);
                }
            }
        }
        frontier = next;
    }
    Ok(visited)
}

/// BFS 传递闭包（防环：frontier 不动点迭代，已产出的对不重复扩展——自环不死循环）。
/// 批 L T3（Debt #59②，ADR-L2）：Result 化 + 墙钟检查点②——每轮 frontier 迭代前
/// 查 exec_deadline（稠密图单轮 O(|frontier|×|base|) 可达秒级，轮粒度足够细；
/// T4 锚定 BFS 重写时保留埋点），超 → ResourceLimit 静态传播（400 语义）
fn transitive_closure<G: Graph>(
    base: &BTreeSet<(Term, Term)>,
    ctx: &ExecCtx<'_, G>,
) -> Result<BTreeSet<(Term, Term)>, ExprError> {
    let mut out = base.clone();
    let mut frontier = base.clone();
    loop {
        if WallInstant::now() > ctx.exec_deadline {
            return Err(ExprError::ResourceLimit(
                "execution wall-clock budget exceeded (debt #59 guard, batch L T3)".to_string(),
            ));
        }
        let mut next = BTreeSet::new();
        for (fs, fe) in &frontier {
            for (bs, be) in base {
                if fe == bs && !out.contains(&(fs.clone(), be.clone())) {
                    next.insert((fs.clone(), be.clone()));
                }
            }
        }
        if next.is_empty() {
            break;
        }
        out.extend(next.iter().cloned());
        frontier = next;
    }
    Ok(out)
}

/// 项模式绑定/一致性检查：变量先查重（已绑定要求 Term 相等），常量项校验相等
fn bind_term(pat: &TermPat, t: &Term, row: &mut Bindings) -> bool {
    match pat {
        TermPat::Var(v) => match row.get(v) {
            Some(existing) => super::physical::term_same_term(existing, t),
            None => {
                row.insert(v.clone(), t.clone());
                true
            }
        },
        TermPat::Iri(i) => matches!(t, Term::NamedNode(n) if n.0 == *i),
        TermPat::Literal(lex, dt, lang, dir) => {
            matches!(t, Term::Literal(l) if super::physical::pat_literal_eq(lex, dt, lang, *dir, l))
        }
        // 批 Q1（ADR-Q2）：triple term 结构递归匹配（成员复用本函数）
        TermPat::TripleTerm(tt) => match t {
            Term::Triple(inner) => {
                let p_term = Term::NamedNode(NamedNode::new(inner.p.0.as_str()));
                bind_term(&tt.s, inner.s(), row)
                    && bind_term(&tt.p, &p_term, row)
                    && bind_term(&tt.o, inner.o(), row)
            }
            _ => false,
        },
        // Reified 经 translate 脱糖（批 Q1 T3）——匹配位不应出现（防御 false）
        TermPat::Reified(_) => false,
        // 与 physical::bind_pat 相同的 v1 简化：BlankNode 模式按常量匹配
        TermPat::BlankNode(b) => matches!(t, Term::BlankNode(x) if x == b),
    }
}
