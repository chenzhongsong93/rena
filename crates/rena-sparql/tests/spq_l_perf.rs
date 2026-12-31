//! 批 L：性能面实证 + 行为锁（P1-L，ADR-L4/L5）
//!
//! ## SPQ-104（T2 挂载）：mem 索引面查询级八形态锚
//! T2 存储层对拍在 STO-081（rena-storage/tests/memory.rs 独立全扫 oracle）；
//! 本文件为**查询级**回归网：八绑定形态经 parse→translate→plan→execute 全管线
//! 在 MemoryDataset 上的结果锚（优化前后双绿——行为不变面，ADR-L5 登记）。
//!
//! ## SPQ-105（T3 挂载）：EXISTS 墙钟预算（Debt #59②，ADR-L2）
//! 红绿证据：
//!   红（2026-08-14）：spq_l_exists_wallclock_reject FAIL——类型面先行（ExecCtx
//!     exec_deadline 字段 + MAX_EXEC_WALLCLOCK 常量）而 exists_match 检查点未落，
//!     断言 Err 实际 Ok（150 行负载全过）。
//!   绿（T3 实现后）：三锁全 ok。
//!   形态注记（评审 O-4）：reject 断言依赖「多次检查点命中」统计必然性——ns 级
//!   预算下首次 exists_match 调用前已经 plan 阶段（µs 级）必过期；纵同 tick，
//!   150 次调用跨 tick 必触。不依赖单次竞速。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；
//! 批次 base commit：2a36e49（T2 绿步后）。
//!
//! ## SPQ-106（T4 挂载）：传递闭包锚定 BFS 语义等价对拍（Debt #35②，ADR-L3）
//! 红绿证据（ADR-L5 形态登记）：等价对拍锁优化前后双绿（行为不变）——红步
//!   证据 = T1 基线（子计划 Self-Review #1：p+ 锚定 6.58s ≈ 双自由 7.16s，
//!   锚不下推实证）；oracle = 测试内联旧实现（frontier×base fixpoint 独立书写，
//!   零共享）+ 零跳自反/双锚可达/不可达/常数自连全形态。
//!   绿（T4 实现后）：对拍锁全 ok + w3c pp 系锚零退化。
//!
//! ## SPQ-107（T5 挂载）：Sequence 锚穿透 + 分桶连接语义等价对拍（Debt #35③）
//! 红绿证据（ADR-L5 形态登记）：等价对拍锁优化前后双绿（行为不变）——红步
//!   证据 = T1 基线（3hop 锚定 15.1ms，笛卡尔连接面）+ 批 I 台账 q_synth_3hop
//!   ~2x；oracle = 测试内联朴素笛卡尔参考（**连接算法独立书写零共享**；左右对集经引擎自身 Iri/闭包臂求值——该共享面由 SPQ-104 八形态 + STO-081 存储层独立 oracle 兜底，T5 双审 B-M-2 限定语）+ 多重集行数锚
//!   （钻石双路由 = 2 行，防分桶去重回归）。
//!   绿（T5 实现后）：对拍锁全 ok + w3c pp 系锚零退化。
//!
//! 覆盖:测试设计§2.2 SPQ-104（mem 索引面查询级八形态锚）+
//!      SPQ-105（EXISTS 墙钟预算：超限拒 400 + 限内放行 + 默认预算锚）+
//!      SPQ-106（传递闭包锚定 BFS 语义等价对拍：四图形态 × 四锚态 × p+
//!      全锚态 / p* 双自由+锚定形态——T4 双审 B-M-1/B-M-2 补锚：非 Iri 内层
//!      邻接表分支 End/Both 锚 + 锚 s p* 形态）+
//!      SPQ-107（Sequence 锚穿透 + 分桶连接：多重集/锚步行/混合形态对拍）

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphName};
use rena_sparql::error::ExprError;
use rena_sparql::exec::{execute_query, physical, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::time::{Duration, Instant};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(nn(s), NamedNode::new(p), nn(o))
}

fn select_rows(ds: &MemoryDataset, sparql: &str) -> Vec<rena_sparql::exec::Bindings> {
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    match execute_query(ds, &alg).unwrap() {
        QueryResult::Select(rows) => rows,
        _ => panic!("非 SELECT"),
    }
}

// ==================== SPQ-104：mem 索引面查询级八形态锚 ====================

/// 查询级播种：默认图 + 命名图混合（与 STO-081 独立构造，查询管线口径）
fn spq104_seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for q in [
        triple("http://ex/s1", "http://ex/p1", "http://ex/o1"),
        triple("http://ex/s1", "http://ex/p2", "http://ex/o2"),
        triple("http://ex/s2", "http://ex/p1", "http://ex/o1"),
        triple("http://ex/s3", "http://ex/p3", "http://ex/o3"),
        Quad {
            g: Some(NamedNode::new("http://ex/g1")),
            ..triple("http://ex/s1", "http://ex/p1", "http://ex/o1")
        },
        Quad {
            g: Some(NamedNode::new("http://ex/g1")),
            ..triple("http://ex/s4", "http://ex/p1", "http://ex/o4")
        },
    ] {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

// 覆盖:测试设计§2.2 SPQ-104（八绑定形态全管线结果锚——默认图视图）
#[test]
fn spq_l_query_level_eight_shapes() {
    let ds = spq104_seed();
    // 形态 → (SPARQL WHERE 体, 期望行数)。?s/?p/?o 投影同一行集
    let cases: [(&str, usize); 8] = [
        ("?s ?p ?o", 4),                                     // 全自由（默认图 4 条）
        ("?s ?p <http://ex/o1>", 2),                         // --o
        ("?s <http://ex/p1> ?o", 2),                         // -p-
        ("?s <http://ex/p1> <http://ex/o1>", 2),             // -po
        ("<http://ex/s1> ?p ?o", 2),                         // s--
        ("<http://ex/s2> ?p <http://ex/o1>", 1),             // s-o
        ("<http://ex/s1> <http://ex/p2> ?o", 1),             // sp-
        ("<http://ex/s1> <http://ex/p1> <http://ex/o1>", 1), // spo
    ];
    for (body, want) in cases {
        let rows = select_rows(&ds, &format!("SELECT ?s ?p ?o WHERE {{ {body} }}"));
        assert_eq!(rows.len(), want, "形态 {body} 行数");
    }
    // 值锚：s-- 形态绑定内容（p 投影集合）
    let rows = select_rows(&ds, "SELECT ?p WHERE { <http://ex/s1> ?p ?o }");
    let mut ps: Vec<&str> = rows
        .iter()
        .filter_map(|r| r.get("p"))
        .filter_map(|t| match t {
            Term::NamedNode(n) => Some(n.0.as_str()),
            _ => None,
        })
        .collect();
    ps.sort_unstable();
    assert_eq!(ps, ["http://ex/p1", "http://ex/p2"]);
    // GRAPH 命名图视图锚（g1 内 sp- 形态）
    let rows = select_rows(
        &ds,
        "SELECT ?o WHERE { GRAPH <http://ex/g1> { <http://ex/s1> <http://ex/p1> ?o } }",
    );
    assert_eq!(rows.len(), 1);
}

// ==================== SPQ-105：EXISTS 墙钟预算三锁 ====================

/// EXISTS 负载（spq_k_exists_profile 同构小规模版）：150 三元组，10% 带 :arc
fn spq105_seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for i in 0..150 {
        tx.insert(&Quad::triple(
            nn(&format!("http://e/s{i}")),
            NamedNode::new("http://e/p"),
            nn(&format!("http://e/o{i}")),
        ))
        .unwrap();
        if i % 10 == 0 {
            tx.insert(&Quad::triple(
                nn(&format!("http://e/s{i}")),
                NamedNode::new("http://e/arc"),
                nn(&format!("http://e/a{i}")),
            ))
            .unwrap();
        }
    }
    tx.commit().unwrap();
    ds
}

const SPQ105_QUERY: &str = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER EXISTS { ?s :arc ?a . BIND(1 AS ?z) } }";

/// 注入墙钟预算执行辅助（spq_k_exists_profile exec_with_budget 同构）：
/// 直构 ExecCtx（exec_deadline = now + budget）跑 plan+execute
fn exec_with_deadline(
    ds: &MemoryDataset,
    budget: Duration,
) -> Result<Vec<rena_sparql::exec::Bindings>, ExprError> {
    exec_with_deadline_q(ds, budget, SPQ105_QUERY)
}

/// 查询参数化变体（T3 双审修复 B-M-1：闭包检查点专项锁复用同一构造点）
fn exec_with_deadline_q(
    ds: &MemoryDataset,
    budget: Duration,
    query: &str,
) -> Result<Vec<rena_sparql::exec::Bindings>, ExprError> {
    let parsed = parse_query(query).unwrap();
    let alg = algebra::translate(&parsed).unwrap();
    let optimized = alg.pattern.clone();
    let g = ds.default_graph().unwrap();
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    let rows_seen_cell = std::cell::Cell::new(0u64);
    let ctx = physical::ExecCtx {
        graph: &g,
        named_graphs: &[],
        service_executor: None,
        union_default: false,
        now_lexical: String::new(),
        active_graph: GraphName::Default,
        active_default_graph: None,
        from_default: Vec::new(),
        from_named: Vec::new(),
        exists_evals: &exists_evals,
        max_exists_evals: physical::MAX_EXISTS_EVALS,
        rows_seen: &rows_seen_cell,
        exec_deadline: Instant::now() + budget,
        union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
        knn_ann_cache: std::rc::Rc::default(),
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        // 批 BB（ADR-BB3）：统计槽默认 None（机械补行——批 AQ 先例）
        score_stats: None,
        // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
    };
    let plan = physical::plan(&optimized).unwrap();
    physical::execute(&plan, &ctx)
}

// 覆盖:测试设计§2.2 SPQ-105（① 超限拒：ns 级预算 → ResourceLimit 静态 400 语义）
#[test]
fn spq_l_exists_wallclock_reject() {
    let ds = spq105_seed();
    let err = exec_with_deadline(&ds, Duration::from_nanos(1))
        .expect_err("ns 级预算 + 150 行 EXISTS 负载 → 墙钟超预算应触 ResourceLimit");
    assert!(
        err.is_static(),
        "ResourceLimit 应为查询级静态错误（不逐行回落），实际：{err}"
    );
    assert!(
        err.to_string().contains("resource limit"),
        "报错应为 resource limit exceeded 语义，实际：{err}"
    );
}

// 覆盖:测试设计§2.2 SPQ-105（② 限内放行：大预算同负载执行成功 + 行数锚）
#[test]
fn spq_l_exists_wallclock_within() {
    let ds = spq105_seed();
    let rows = exec_with_deadline(&ds, Duration::from_secs(3600)).expect("大预算应放行");
    assert_eq!(rows.len(), 15, "150 行 10% 带 arc → EXISTS 真 15 行");
}

// 覆盖:测试设计§2.2 SPQ-105（③ 默认预算锚：MAX_EXEC_WALLCLOCK 定标值锁 +
// 默认通路（execute_query 生产构造点）EXISTS 负载放行）
#[test]
fn spq_l_exists_wallclock_default_anchor() {
    // 定标锚（ADR-L2：T1 合法负载 20k=5.77s ×10 ≈ 57.7s → 60s，≥30s 产品级下限）
    assert_eq!(physical::MAX_EXEC_WALLCLOCK, Duration::from_secs(60));
    // 默认通路（exec/mod.rs 生产构造点注入 deadline）放行 + 行数锚
    let ds = spq105_seed();
    let rows = select_rows(&ds, SPQ105_QUERY);
    assert_eq!(rows.len(), 15);
}

// ==================== SPQ-106：传递闭包锚定 BFS 语义等价对拍 ====================

/// 对拍 oracle（零共享：测试内联独立书写的 fixpoint 可达性 + nodes(G) 零跳自反，
/// 不经被测 path.rs 任何代码路径）
mod oracle {
    use std::collections::{BTreeSet, HashSet};

    /// p+ 可达对：frontier×base 不动点（朴素独立实现）
    pub fn reach(edges: &HashSet<(String, String)>) -> BTreeSet<(String, String)> {
        let mut out: BTreeSet<(String, String)> = edges.iter().cloned().collect();
        loop {
            let mut next = out.clone();
            for (fs, fe) in &out {
                for (bs, be) in edges {
                    if fe == bs {
                        next.insert((fs.clone(), be.clone()));
                    }
                }
            }
            if next.len() == out.len() {
                break;
            }
            out = next;
        }
        out
    }

    /// nodes(G)：主语 ∪ 宾语
    pub fn nodes(edges: &HashSet<(String, String)>) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for (s, o) in edges {
            out.insert(s.clone());
            out.insert(o.clone());
        }
        out
    }

    /// p* 可达对：p+ ∪ 零跳自反（nodes(G) 恒等 + 查询锚定常数自连——
    /// 常数不在 nodes(G) 亦自连，W3C zero_or_*_set 语义）
    pub fn reach_star(
        edges: &HashSet<(String, String)>,
        query_consts: &[&str],
    ) -> BTreeSet<(String, String)> {
        let mut out = reach(edges);
        for n in nodes(edges) {
            out.insert((n.clone(), n));
        }
        for c in query_consts {
            out.insert((c.to_string(), c.to_string()));
        }
        out
    }
}

/// 四图形态播种（各自独立数据集，谓词同 :next）：链 / 环+尾 / 自环 / 钻石多路由
fn spq106_seed(shape: &str) -> (MemoryDataset, std::collections::HashSet<(String, String)>) {
    let edge_strs: Vec<(String, String)> = match shape {
        "chain" => (0..9)
            .map(|i| (format!("http://g/s{i}"), format!("http://g/s{}", i + 1)))
            .collect(),
        "cycle" => vec![
            ("http://g/c0".into(), "http://g/c1".into()),
            ("http://g/c1".into(), "http://g/c2".into()),
            ("http://g/c2".into(), "http://g/c0".into()),
            ("http://g/c2".into(), "http://g/c3".into()),
        ],
        "selfloop" => vec![
            ("http://g/x0".into(), "http://g/x0".into()),
            ("http://g/x0".into(), "http://g/x1".into()),
        ],
        "diamond" => vec![
            ("http://g/d0".into(), "http://g/a1".into()),
            ("http://g/a1".into(), "http://g/d3".into()),
            ("http://g/d0".into(), "http://g/b1".into()),
            ("http://g/b1".into(), "http://g/d3".into()),
            ("http://g/d3".into(), "http://g/d4".into()),
        ],
        _ => unreachable!(),
    };
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let mut set = std::collections::HashSet::new();
    for (a, b) in &edge_strs {
        tx.insert(&triple(a, "http://g/next", b)).unwrap();
        set.insert((a.clone(), b.clone()));
    }
    tx.commit().unwrap();
    (ds, set)
}

/// 查询结果 → 字符串对集合（?s/?o 投影 NamedNode 提取）
fn pairs_of(rows: &[rena_sparql::exec::Bindings]) -> std::collections::BTreeSet<(String, String)> {
    rows.iter()
        .map(|r| {
            let s = match r.get("s") {
                Some(Term::NamedNode(n)) => n.0.clone(),
                other => panic!("?s 非 NamedNode：{other:?}"),
            };
            let o = match r.get("o") {
                Some(Term::NamedNode(n)) => n.0.clone(),
                other => panic!("?o 非 NamedNode：{other:?}"),
            };
            (s, o)
        })
        .collect()
}

// 覆盖:测试设计§2.2 SPQ-106（四图形态 × 四锚态 × p+/p* 全对拍）
#[test]
fn spq_l_closure_anchor_equiv() {
    for shape in ["chain", "cycle", "selfloop", "diamond"] {
        let (ds, edges) = spq106_seed(shape);
        let reach = oracle::reach(&edges);
        let reach_star = oracle::reach_star(&edges, &[]);
        let first = edges.iter().next().unwrap().0.clone();
        let last_sink = {
            // 可达末端（出边为空的节点；cycle 无汇点则取 c3）
            let sinks: Vec<String> = oracle::nodes(&edges)
                .iter()
                .filter(|n| !edges.iter().any(|(s, _)| s == *n))
                .cloned()
                .collect();
            sinks
                .first()
                .cloned()
                .unwrap_or_else(|| "http://g/c3".to_string())
        };

        // ① 双自由 p+ / p*
        let rows = select_rows(
            &ds,
            "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s :next+ ?o }",
        );
        assert_eq!(pairs_of(&rows), reach, "{shape} 双自由 p+");
        let rows = select_rows(
            &ds,
            "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s :next* ?o }",
        );
        assert_eq!(pairs_of(&rows), reach_star, "{shape} 双自由 p*");

        // ② 锚 s p+（结果 = reach 过滤 s==锚；?s 经 BIND 补投影）
        let want: std::collections::BTreeSet<(String, String)> =
            reach.iter().filter(|(s, _)| *s == first).cloned().collect();
        let rows = select_rows(
            &ds,
            &format!(
                "PREFIX : <http://g/> SELECT ?s ?o WHERE {{ <{first}> :next+ ?o . BIND(<{first}> AS ?s) }}"
            ),
        );
        assert_eq!(pairs_of(&rows), want, "{shape} 锚 s p+");

        // ③ 锚 o p+（结果 = reach 过滤 o==锚）
        let want: std::collections::BTreeSet<(String, String)> = reach
            .iter()
            .filter(|(_, o)| *o == last_sink)
            .cloned()
            .collect();
        let rows = select_rows(
            &ds,
            &format!(
                "PREFIX : <http://g/> SELECT ?s ?o WHERE {{ ?s :next+ <{last_sink}> . BIND(<{last_sink}> AS ?o) }}"
            ),
        );
        assert_eq!(pairs_of(&rows), want, "{shape} 锚 o p+");

        // ④ 双锚 p+：可达 → 恰 1 行；不可达 → 0 行
        let reachable = reach.contains(&(first.clone(), last_sink.clone()));
        let rows = select_rows(
            &ds,
            &format!(
                "PREFIX : <http://g/> SELECT ?s ?o WHERE {{ <{first}> :next+ <{last_sink}> . BIND(<{first}> AS ?s) . BIND(<{last_sink}> AS ?o) }}"
            ),
        );
        assert_eq!(
            rows.len(),
            if reachable { 1 } else { 0 },
            "{shape} 双锚 p+ 可达性（{first} → {last_sink} = {reachable}）"
        );
        // 反向必不可达（chain/diamond 无回边；cycle/selfloop 跳过反向断言）
        if shape == "chain" || shape == "diamond" {
            let rows = select_rows(
                &ds,
                &format!(
                    "PREFIX : <http://g/> SELECT ?s ?o WHERE {{ <{last_sink}> :next+ <{first}> . BIND(<{last_sink}> AS ?s) . BIND(<{first}> AS ?o) }}"
                ),
            );
            assert_eq!(rows.len(), 0, "{shape} 双锚 p+ 反向不可达");
        }

        // ⑤ 零跳自反常数自连：缺席节点 :absent :next* :absent → 恰 1 行
        let rows = select_rows(
            &ds,
            "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/absent> :next* <http://g/absent> . BIND(<http://g/absent> AS ?s) . BIND(<http://g/absent> AS ?o) }",
        );
        assert_eq!(rows.len(), 1, "{shape} 缺席常数零跳自连");
    }
}

// 覆盖:测试设计§2.2 SPQ-106（GRAPH 命名图作用域 + 环回自身可达锚）
#[test]
fn spq_l_closure_anchor_graph_scope() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    // 默认图：a→b；命名图 g1：a→b→c→a（环）
    tx.insert(&triple("http://g/a", "http://g/next", "http://g/b"))
        .unwrap();
    for (x, y) in [
        ("http://g/a", "http://g/b"),
        ("http://g/b", "http://g/c"),
        ("http://g/c", "http://g/a"),
    ] {
        tx.insert(&Quad {
            g: Some(NamedNode::new("http://ex/g1")),
            ..triple(x, "http://g/next", y)
        })
        .unwrap();
    }
    tx.commit().unwrap();
    // 默认图锚定：a →+ 仅 b（命名图边不串）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?o WHERE { <http://g/a> :next+ ?o }",
    );
    assert_eq!(rows.len(), 1, "默认图锚定 p+ 仅见默认图边");
    // 命名图环回：a →+ {a,b,c}（环回自身可达）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?o WHERE { GRAPH <http://ex/g1> { <http://g/a> :next+ ?o } }",
    );
    let mut os: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("o"))
        .filter_map(|t| match t {
            Term::NamedNode(n) => Some(n.0.clone()),
            _ => None,
        })
        .collect();
    os.sort();
    assert_eq!(
        os,
        ["http://g/a", "http://g/b", "http://g/c"],
        "命名图环回自身可达"
    );
}

// 覆盖:测试设计§2.2 SPQ-105（检查点②专项锁，T3 双审修复 B-M-1：墙钟触闭包
// 超限路径——双自由 p+（transitive_closure 每轮检查点）+ 锚定 p+（bfs_store
// 每层检查点，T4 重写后埋点保留实证）双形态，ns 预算 → ResourceLimit 静态）
#[test]
fn spq_l_closure_wallclock_reject() {
    let (ds, _) = spq106_seed("chain");
    let err = exec_with_deadline_q(
        &ds,
        Duration::from_nanos(1),
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s :next+ ?o }",
    )
    .expect_err("ns 预算 → 双自由闭包首轮 frontier 检查点应触 ResourceLimit");
    assert!(
        err.is_static() && err.to_string().contains("resource limit"),
        "闭包超限应为静态 resource limit，实际：{err}"
    );
    let err = exec_with_deadline_q(
        &ds,
        Duration::from_nanos(1),
        "PREFIX : <http://g/> SELECT ?o WHERE { <http://g/s0> :next+ ?o }",
    )
    .expect_err("ns 预算 → 锚定 BFS 首层检查点应触 ResourceLimit（T4 埋点保留）");
    assert!(
        err.is_static() && err.to_string().contains("resource limit"),
        "锚定闭包超限应为静态 resource limit，实际：{err}"
    );
}

// ==================== SPQ-107：Sequence 锚穿透 + 分桶连接对拍 ====================

/// 钻石多路由播种：d0 -p→ m1 -q→ x；d0 -p→ m2 -q→ x（双路由同终点——
/// 多重集语义源：:d0 :p/:q ?o 应出 2 行同 o=x，§18.5 定长路径多路由保留）+
/// 链尾 x -q→ y；旁枝 d9 -p→ m9 -q→ z
fn spq107_seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for (s, p, o) in [
        ("http://g/d0", "http://g/p", "http://g/m1"),
        ("http://g/m1", "http://g/q", "http://g/x"),
        ("http://g/d0", "http://g/p", "http://g/m2"),
        ("http://g/m2", "http://g/q", "http://g/x"),
        ("http://g/x", "http://g/q", "http://g/y"),
        ("http://g/d9", "http://g/p", "http://g/m9"),
        ("http://g/m9", "http://g/q", "http://g/z"),
    ] {
        tx.insert(&triple(s, p, o)).unwrap();
    }
    tx.commit().unwrap();
    ds
}

/// 朴素笛卡尔参考（零共享 oracle）：独立两查询取左/右对集，测试内嵌套循环连接
fn oracle_sequence(
    ds: &MemoryDataset,
    left_where: &str,
    right_where: &str,
) -> Vec<(String, String)> {
    let left = select_rows(
        ds,
        &format!("PREFIX : <http://g/> SELECT ?s ?o WHERE {{ {left_where} }}"),
    );
    let right = select_rows(
        ds,
        &format!("PREFIX : <http://g/> SELECT ?s ?o WHERE {{ {right_where} }}"),
    );
    let grab = |r: &rena_sparql::exec::Bindings| -> (String, String) {
        let s = match r.get("s") {
            Some(Term::NamedNode(n)) => n.0.clone(),
            other => panic!("?s 非 NamedNode：{other:?}"),
        };
        let o = match r.get("o") {
            Some(Term::NamedNode(n)) => n.0.clone(),
            other => panic!("?o 非 NamedNode：{other:?}"),
        };
        (s, o)
    };
    let left: Vec<_> = left.iter().map(grab).collect();
    let right: Vec<_> = right.iter().map(grab).collect();
    let mut out = Vec::new();
    for (ls, le) in &left {
        for (rs, re) in &right {
            if le == rs {
                out.push((ls.clone(), re.clone()));
            }
        }
    }
    out.sort();
    out
}

/// 多重集对拍（排序 Vec 逐行相等——保多重集行数，非集合去重）
fn sorted_pairs(rows: &[rena_sparql::exec::Bindings]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = rows
        .iter()
        .map(|r| {
            let s = match r.get("s") {
                Some(Term::NamedNode(n)) => n.0.clone(),
                other => panic!("?s 非 NamedNode：{other:?}"),
            };
            let o = match r.get("o") {
                Some(Term::NamedNode(n)) => n.0.clone(),
                other => panic!("?o 非 NamedNode：{other:?}"),
            };
            (s, o)
        })
        .collect();
    out.sort();
    out
}

// 覆盖:测试设计§2.2 SPQ-107（Sequence 四形态对拍：双自由/锚 s/锚 o/双锚 ×
// 多重集钻石数据 + 3hop 链 + 闭包内嵌混合形态）
#[test]
fn spq_l_sequence_anchor_equiv() {
    let ds = spq107_seed();
    // oracle：左 = :p 全对，右 = :q 全对（双自由参考）
    let want_free = oracle_sequence(&ds, "?s :p ?o", "?s :q ?o");

    // ① 双自由 ?s :p/:q ?o——多重集对拍（钻石双路由 = 2 行 (d0,x)）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s :p/:q ?o }",
    );
    assert_eq!(sorted_pairs(&rows), want_free, "双自由 Sequence 多重集对拍");
    assert_eq!(
        want_free
            .iter()
            .filter(|(s, o)| s == "http://g/d0" && o == "http://g/x")
            .count(),
        2,
        "钻石双路由多重集 = 2 行（分桶去重即回归）"
    );

    // ② 锚 s：:d0 :p/:q ?o——锚定步行（逐左行 end 点查）
    let want: Vec<(String, String)> = want_free
        .iter()
        .filter(|(s, _)| s == "http://g/d0")
        .cloned()
        .collect();
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/d0> :p/:q ?o . BIND(<http://g/d0> AS ?s) }",
    );
    assert_eq!(sorted_pairs(&rows), want, "锚 s Sequence 对拍");

    // ③ 锚 o：?s :p/:q <http://g/x>——End 锚经 T4 Iri 下推收窄右侧
    let want: Vec<(String, String)> = want_free
        .iter()
        .filter(|(_, o)| o == "http://g/x")
        .cloned()
        .collect();
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s :p/:q <http://g/x> . BIND(<http://g/x> AS ?o) }",
    );
    assert_eq!(sorted_pairs(&rows), want, "锚 o Sequence 对拍");

    // ④ 双锚：:d0 :p/:q <http://g/x>（多重集 2 行）+ 不可达双锚 0 行
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/d0> :p/:q <http://g/x> . BIND(<http://g/d0> AS ?s) . BIND(<http://g/x> AS ?o) }",
    );
    assert_eq!(rows.len(), 2, "双锚多重集 2 行");
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/d0> :p/:q <http://g/z> . BIND(<http://g/d0> AS ?s) . BIND(<http://g/z> AS ?o) }",
    );
    assert_eq!(rows.len(), 0, "双锚不可达 0 行");

    // ⑤ 3hop 链（synth 同构小规模）：:c0 :next/:next/:next 锚定步行 = 恰 s3
    let (cds, _) = spq106_seed("chain");
    let rows = select_rows(
        &cds,
        "PREFIX : <http://g/> SELECT ?o WHERE { <http://g/s0> :next/:next/:next ?o }",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get("o"),
        Some(&Term::NamedNode(NamedNode::new("http://g/s3"))),
        "3hop 锚定步行落点 s3"
    );

    // ⑥ 混合形态：Sequence 内嵌闭包（:s0 :next/:next+ ?o——右侧闭包全量求值 +
    // 分桶连接；oracle = :next 左对 × :next+ 右对笛卡尔）
    let want = oracle_sequence(&cds, "?s :next ?o", "?s :next+ ?o");
    let want: Vec<(String, String)> = want
        .iter()
        .filter(|(s, _)| s == "http://g/s0")
        .cloned()
        .collect();
    let rows = select_rows(
        &cds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/s0> :next/:next+ ?o . BIND(<http://g/s0> AS ?s) }",
    );
    assert_eq!(sorted_pairs(&rows), want, "Sequence 内嵌闭包锚定对拍");
}

// 覆盖:测试设计§2.2 SPQ-106（T4 双审修复 B-M-1：非 Iri 内层锚定——邻接表
// 分支 End/Both 锚（reached 旗标驻留面）三锁：(p/q)+ 钻石数据）
#[test]
fn spq_l_closure_anchor_non_iri_inner() {
    let ds = spq107_seed();
    // (p/q)+ 基对：d0→x（双路由去重为 1 对）+ d9→z；无更长链（x/z 无 p 出边）
    // ① End 锚：?s (:p/:q)+ <x> → 恰 {(d0,x)}（逆向邻接 BFS 分支）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s (:p/:q)+ <http://g/x> . BIND(<http://g/x> AS ?o) }",
    );
    assert_eq!(
        sorted_pairs(&rows),
        [("http://g/d0".to_string(), "http://g/x".to_string())],
        "非 Iri 内层 End 锚（逆向邻接 BFS）"
    );
    // ② Both 锚可达：:d0 (:p/:q)+ :x → 1 行（stop 提前终止分支）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/d0> (:p/:q)+ <http://g/x> . BIND(<http://g/d0> AS ?s) . BIND(<http://g/x> AS ?o) }",
    );
    assert_eq!(rows.len(), 1, "非 Iri 内层 Both 锚可达（stop 分支）");
    // ③ Both 锚不可达：:d0 (:p/:q)+ :z → 0 行
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/d0> (:p/:q)+ <http://g/z> . BIND(<http://g/d0> AS ?s) . BIND(<http://g/z> AS ?o) }",
    );
    assert_eq!(rows.len(), 0, "非 Iri 内层 Both 锚不可达");
}

// 覆盖:测试设计§2.2 SPQ-106（T4 双审修复 B-M-2：p* 锚定形态对拍——锚 s p* =
// BFS ≥1 跳 ∪ 锚点自连（run_on 注入）；锚 o p* = 逆向 BFS ∪ 自连）
#[test]
fn spq_l_closure_anchor_star() {
    let (ds, edges) = spq106_seed("chain");
    let reach_star = oracle::reach_star(&edges, &[]);
    // ① 锚 s p*：:s0 :next* ?o → reach* 过滤 s==s0（含 (s0,s0) 自连）
    let want: std::collections::BTreeSet<(String, String)> = reach_star
        .iter()
        .filter(|(s, _)| *s == "http://g/s0")
        .cloned()
        .collect();
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/s0> :next* ?o . BIND(<http://g/s0> AS ?s) }",
    );
    assert_eq!(pairs_of(&rows), want, "锚 s p*（BFS ∪ 自连注入）");
    assert_eq!(rows.len(), 10, "s0..s9 全链 + 自连 = 10 行");
    // ② 锚 o p*：?s :next* <s3> → reach* 过滤 o==s3（含 (s3,s3)）
    let want: std::collections::BTreeSet<(String, String)> = reach_star
        .iter()
        .filter(|(_, o)| *o == "http://g/s3")
        .cloned()
        .collect();
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s :next* <http://g/s3> . BIND(<http://g/s3> AS ?o) }",
    );
    assert_eq!(pairs_of(&rows), want, "锚 o p*（逆向 BFS ∪ 自连注入）");
    assert_eq!(rows.len(), 4, "s0..s3 + 自连 = 4 行");
    // ③ 双锚 p* a≠b 可达/不可达（注入对 (a,a)/(b,b) 被 bind_term 滤除口径）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/s0> :next* <http://g/s3> . BIND(<http://g/s0> AS ?s) . BIND(<http://g/s3> AS ?o) }",
    );
    assert_eq!(rows.len(), 1, "双锚 p* 可达");
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { <http://g/s3> :next* <http://g/s0> . BIND(<http://g/s3> AS ?s) . BIND(<http://g/s0> AS ?o) }",
    );
    assert_eq!(rows.len(), 0, "双锚 p* 反向不可达");
}

// 覆盖:测试设计§2.2 SPQ-106（T4 双审 A 审 I-1 回归锁：Inverse 包裹闭包的锚定
// 零跳自连——run_on 注入条件透视 Inverse 链前，`^:p*` 锚定静默丢 (a,a) 行：
// 实证差集 = 零跳自连对；修复 = is_zero_capable 透视 Inverse（自连对换向不变，
// 语义安全）。红绿证据：红 = 本锁三断言修复前 FAIL 实证（:a ^:p* ?o 丢 (a,a)；
// ?s ^:p* :a 0 行）；绿 = 修复后全 ok）
#[test]
fn spq_l_closure_inverse_zero_hop_anchor() {
    // 图：:c :p :a（a 在 nodes(G) 且无环回——零跳自连唯一来源 = 注入/zero_pairs）
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&triple("http://g/c", "http://g/p", "http://g/a"))
        .unwrap();
    tx.commit().unwrap();

    // ① :a ^:p* ?o → {a（零跳自连）, c（逆一跳）}（修复前丢 a = 1 行回归）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?o WHERE { <http://g/a> ^:p* ?o }",
    );
    let mut os: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("o"))
        .filter_map(|t| match t {
            Term::NamedNode(n) => Some(n.0.clone()),
            _ => None,
        })
        .collect();
    os.sort();
    assert_eq!(
        os,
        ["http://g/a", "http://g/c"],
        "Inverse(ZeroOrMore) 锚定零跳自连（I-1 回归锁）"
    );

    // ② ?s ^:p* :a → {a}（零跳自连唯一行；修复前 0 行）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s WHERE { ?s ^:p* <http://g/a> }",
    );
    assert_eq!(rows.len(), 1, "Inverse(ZeroOrMore) End 锚零跳自连");

    // ③ 双锚 :a ^:p* :a → 1 行（零跳自连）；:a ^:p+ :a → 0 行（无环回，p+ 不含零跳）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s WHERE { <http://g/a> ^:p* <http://g/a> . BIND(<http://g/a> AS ?s) }",
    );
    assert_eq!(rows.len(), 1, "双锚 ^:p* 自连");
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s WHERE { <http://g/a> ^:p+ <http://g/a> . BIND(<http://g/a> AS ?s) }",
    );
    assert_eq!(rows.len(), 0, "双锚 ^:p+ 无环回不含零跳");

    // ④ 括号对照形态 :a (^:p)* ?o —— 修复前后均 2 行（不受 I-1 影响的旁证锚）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?o WHERE { <http://g/a> (^:p)* ?o }",
    );
    assert_eq!(rows.len(), 2, "括号 (^:p)* 对照形态不受影响");

    // ⑤ 缺席常数 ^:p* 自连（修复顺带清偿的既有规范 gap——A 审 O-2：旧版注入
    // 条件不透视 Inverse，:absent ^:p* :absent 旧 0 行；zero_or_*_set 语义应 1 行。
    // 红线 6 行为改善登记：子计划 Self-Review #4）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s WHERE { <http://g/absent> ^:p* <http://g/absent> . BIND(<http://g/absent> AS ?s) }",
    );
    assert_eq!(rows.len(), 1, "缺席常数 ^:p* 自连（规范 gap 顺带清偿）");
}

// 覆盖:测试设计§2.2 SPQ-107（T5 双审修复 B-M-1：同键笛卡尔放大形态——左支
// 双路由汇入同一连接键 le（bucket 同键多 ls）× 右支同 rs 多行（N×M=2×2=4 行
// 放大锚；bucket.entry「覆盖而非 append」变异必红）
#[test]
fn spq_l_sequence_bucket_multiset_amplification() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    // d0 -p→ m 且 d0 -r→ m（Alternative 双路由同终点 m = 左支 (d0,m)×2 多重集）；
    // m -q→ x 且 m -q→ y（右支同 rs=m 两行）→ (p|r)/q 结果 = 2×2 = 4 行
    for (s, p, o) in [
        ("http://g/d0", "http://g/p", "http://g/m"),
        ("http://g/d0", "http://g/r", "http://g/m"),
        ("http://g/m", "http://g/q", "http://g/x"),
        ("http://g/m", "http://g/q", "http://g/y"),
    ] {
        tx.insert(&triple(s, p, o)).unwrap();
    }
    tx.commit().unwrap();
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s (:p|:r)/:q ?o }",
    );
    let got = sorted_pairs(&rows);
    assert_eq!(
        got.len(),
        4,
        "N×M 放大 = 4 行（2 左路由 × 2 右行），实际 {got:?}"
    );
    assert_eq!(
        got,
        [
            ("http://g/d0".to_string(), "http://g/x".to_string()),
            ("http://g/d0".to_string(), "http://g/x".to_string()),
            ("http://g/d0".to_string(), "http://g/y".to_string()),
            ("http://g/d0".to_string(), "http://g/y".to_string()),
        ],
        "多重集逐行（同 (d0,x)×2 + (d0,y)×2）"
    );
}

// 覆盖:测试设计§2.2 SPQ-107（T5 双审 A 审 C-1 回归锁：Sequence 内嵌 ZeroOrMore
// 受锚形态——零跳自反对是**内部连接键**而非端点过滤面（(le,le) 零对与左支
// (ls,le) 连接产出行），锚定 BFS 不产零对 + run_on 注入只认顶层形态 → 静默
// 缺行。修复 = ZeroOrMore 锚定臂补锚点自连对（论证：锚链必终于顶层 IRI 常数，
// 经 run_on bind_term 过滤后仅两锚点自连对可影响最终行集；锚不在 nodes(G) 时
// 自连对无邻接可连、无害）。红绿证据：红 = 本锁 ①②③ 修复前 FAIL 实证
// （`?s :p/:q* :e` 0 行丢 (a,e)；`:a :p*/:q ?o` 0 行丢 o=x）；绿 = 修复后全 ok）
#[test]
fn spq_l_sequence_zero_or_more_anchor_regression() {
    // 数据（A 审 C-1 实证同构）：:a :p :e . :a :q :x .
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for (s, p, o) in [
        ("http://g/a", "http://g/p", "http://g/e"),
        ("http://g/a", "http://g/q", "http://g/x"),
    ] {
        tx.insert(&triple(s, p, o)).unwrap();
    }
    tx.commit().unwrap();

    // ① 右支 ZeroOrMore × End 锚：?s :p/:q* :e → 恰 (a,e)（零 q 跳路由 (e,e) 连接键）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s WHERE { ?s :p/:q* <http://g/e> }",
    );
    assert_eq!(
        rows.len(),
        1,
        "右支 ZeroOrMore × End 锚（零跳连接键 (e,e)）"
    );

    // ② 左支 ZeroOrMore × Start 锚：:a :p*/:q ?o → 恰 o=x（零 p 跳 (a,a) + 一跳 q）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?o WHERE { <http://g/a> :p*/:q ?o }",
    );
    assert_eq!(
        rows.len(),
        1,
        "左支 ZeroOrMore × Start 锚（零跳连接键 (a,a)）"
    );

    // ③ 双锚零跳直达：:a :p*/:q* :x → 1 行（(a,a) 零 p 跳 + (a,x) q；另 (a,e)+(e∉q 域)）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s WHERE { <http://g/a> :p*/:q* <http://g/x> . BIND(<http://g/a> AS ?s) }",
    );
    assert_eq!(rows.len(), 1, "双支 ZeroOrMore × Both 锚零跳直达");

    // ④ Inverse 透视形态：?s :p/^(:q*) :e —— ^(:q*) = Inverse(ZeroOrMore)，
    // End 锚换向穿入（等价形态：:e :q* 逆向上游）→ :a 经 (e,e) 零跳连接 = 1 行
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s WHERE { ?s :p/^(:q*) <http://g/e> }",
    );
    assert_eq!(
        rows.len(),
        1,
        "Inverse(ZeroOrMore) 右支 × End 锚（换向穿透）"
    );

    // ⑤ 对照（修复前后均不变）：双自由 ?s :p/:q* ?o = 恰 [(a,e)]——p 边仅
    // a→e，(e,e) 零跳连接出 (a,e)；(a,x) 需 p 边 a→a 不存在不构成路由
    // （双审修复轮自纠：初版对照误列 (a,x)，推演修正）
    let rows = select_rows(
        &ds,
        "PREFIX : <http://g/> SELECT ?s ?o WHERE { ?s :p/:q* ?o }",
    );
    let got = sorted_pairs(&rows);
    assert_eq!(
        got,
        [("http://g/a".to_string(), "http://g/e".to_string())],
        "双自由对照（零跳行 (a,e) 在列）"
    );
}
