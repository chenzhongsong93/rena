//! 批 Q2 T6：Debt #63（unionDefaultGraph 视图查询级缓存 + by_s 索引，ADR-Q2-6）
//! 行为锁（SPQ-171~174，P1-Q2）
//!
//! ## 性质（红绿证据口径）
//!
//! 本文件为**等价性不变量锁 + 一次性物化计数锁**：UnionView 缓存是零行为变化
//! 优化——union 开态结果集须与旧「每次调用重建 HashSet 全扫」逐字一致
//! （SPQ-171~173 三形态/去重/BFS 面）；性能清偿证据 = SPQ-174 计数对拍：
//! 多模式 BGP 一次查询内存储全扫恰 1 次（旧 = 每模式 1 次，Debt #63 放大面）。
//! 红步非功能 FAIL 面（纯优化，旧实现结果集本就正确）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-171~174（批 Q2 union 视图缓存面）

use std::cell::Cell;
use std::rc::Rc;

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{
    execute_query, execute_query_with_config, Bindings, ExecConfig, QueryResult,
};
use rena_sparql::parser::parse_query;
use rena_storage::dataset::{Graph, TenantId};
use rena_storage::error::StorageError;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(nn(s), NamedNode::new(p), nn(o))
}

fn in_graph(g: &str, q: Quad) -> Quad {
    Quad {
        g: Some(NamedNode::new(g)),
        ..q
    }
}

/// 夹具：默认图 2 条 + 命名图 g1 2 条 + g2 2 条——含跨图重复
/// (s1,p1,o1)（默认 + g1）与 BFS 链边 a→b（默认）→ b→c（g1）→ c→d（g2）
fn seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for q in [
        triple("http://ex/s1", "http://ex/p1", "http://ex/o1"),
        triple("http://ex/s2", "http://ex/p1", "http://ex/o2"),
        triple("http://ex/a", "http://ex/next", "http://ex/b"),
        in_graph(
            "http://ex/g1",
            triple("http://ex/s3", "http://ex/p2", "http://ex/o3"),
        ),
        in_graph(
            "http://ex/g1",
            triple("http://ex/s1", "http://ex/p1", "http://ex/o1"),
        ),
        in_graph(
            "http://ex/g1",
            triple("http://ex/b", "http://ex/next", "http://ex/c"),
        ),
        in_graph(
            "http://ex/g2",
            triple("http://ex/s4", "http://ex/p3", "http://ex/o1"),
        ),
        in_graph(
            "http://ex/g2",
            triple("http://ex/c", "http://ex/next", "http://ex/d"),
        ),
    ] {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn select_union(ds: &MemoryDataset, sparql: &str, union: bool) -> Vec<Bindings> {
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    let cfg = ExecConfig {
        union_default: union,
        ..Default::default()
    };
    match execute_query_with_config(ds, &alg, &cfg).unwrap() {
        QueryResult::Select(rows) => rows,
        _ => panic!("非 SELECT"),
    }
}

/// 提取单列 IRI 词法并排序（集合比较——结果序非契约）
fn sorted_col(rows: &[Bindings], var: &str) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .map(|r| match r.get(var) {
            Some(Term::NamedNode(n)) => n.0.clone(),
            other => panic!("{var} 应绑定 IRI，实际 {other:?}"),
        })
        .collect();
    v.sort();
    v
}

// 覆盖:测试设计§2.2 SPQ-171（union 开态结果集三形态等价：全自由 / s 绑定走
// by_s 点查 / p、o 约束走 all 遍历过滤——期望集逐字锚 + 关态对拍）
#[test]
fn spq171_union_result_set_three_shapes() {
    let ds = seed();
    // ① 全自由：默认 3 + 命名 4 − 跨图重复 1 = 6 行
    let rows = select_union(&ds, "SELECT ?s WHERE { ?s ?p ?o }", true);
    assert_eq!(
        sorted_col(&rows, "s"),
        [
            "http://ex/a",
            "http://ex/b",
            "http://ex/c",
            "http://ex/s1",
            "http://ex/s2",
            "http://ex/s3",
            "http://ex/s4"
        ],
        "union 全自由 = 默认∪命名去重"
    );
    let rows = select_union(&ds, "SELECT ?s WHERE { ?s ?p ?o }", false);
    assert_eq!(
        sorted_col(&rows, "s"),
        ["http://ex/a", "http://ex/s1", "http://ex/s2"],
        "关态仅默认图"
    );
    // ② s 绑定（by_s 点查通路）：跨图重复恰 1 行
    let rows = select_union(&ds, "SELECT ?o WHERE { <http://ex/s1> ?p ?o }", true);
    assert_eq!(sorted_col(&rows, "o"), ["http://ex/o1"], "s 绑定去重");
    // ③ p / o 约束（all 遍历 + 过滤通路）
    let rows = select_union(&ds, "SELECT ?s WHERE { ?s <http://ex/p1> ?o }", true);
    assert_eq!(
        sorted_col(&rows, "s"),
        ["http://ex/s1", "http://ex/s2"],
        "p 约束"
    );
    let rows = select_union(&ds, "SELECT ?s WHERE { ?s ?p <http://ex/o1> }", true);
    assert_eq!(
        sorted_col(&rows, "s"),
        ["http://ex/s1", "http://ex/s4"],
        "o 约束跨图命中"
    );
}

// 覆盖:测试设计§2.2 SPQ-172（跨图去重首见序：同 (s,p,o) 三图出现 → union
// 视图恰 1 行；仅命名图间重复同口径）
#[test]
fn spq172_union_cross_graph_dedup() {
    let ds = seed();
    // (s1,p1,o1) 在默认 + g1 两图出现
    let rows = select_union(
        &ds,
        "SELECT ?p WHERE { <http://ex/s1> <http://ex/p1> <http://ex/o1> }",
        true,
    );
    assert_eq!(rows.len(), 1, "默认+g1 重复三元组视图恰 1 行");
    // 三形态计数对拍：全自由下该三元组贡献恰 1 行
    let rows = select_union(
        &ds,
        "SELECT ?s ?p ?o WHERE { ?s <http://ex/p1> <http://ex/o1> }",
        true,
    );
    assert_eq!(rows.len(), 1, "全约束形态同三元组恰 1 行");
}

// 覆盖:测试设计§2.2 SPQ-173（BFS×union：传递闭包跨图走边——链 a→b（默认）→
// b→c（g1）→ c→d（g2），by_s 逐跳点查实证；关态仅默认图一跳）
#[test]
fn spq173_bfs_over_union_view() {
    let ds = seed();
    let rows = select_union(
        &ds,
        "SELECT ?x WHERE { <http://ex/a> <http://ex/next>+ ?x }",
        true,
    );
    assert_eq!(
        sorted_col(&rows, "x"),
        ["http://ex/b", "http://ex/c", "http://ex/d"],
        "union 开态闭包跨图走边"
    );
    let rows = select_union(
        &ds,
        "SELECT ?x WHERE { <http://ex/a> <http://ex/next>+ ?x }",
        false,
    );
    assert_eq!(sorted_col(&rows, "x"), ["http://ex/b"], "关态闭包仅默认图");
}

/// 存储调用计数包装（SPQ-174 一次性物化证据）：Graph 全方法委托，
/// quads / quads_in_graph 调用计数；full_scan 子计数 = (s,p,o) 全 None 的
/// 无过滤全段扫调用（视图构建签名——逐图过滤下推路由不触无过滤全扫，
/// T7 双轨路由鉴别器）
struct CountingGraph {
    inner: rena_storage::memory::MemoryGraph,
    quads_calls: Rc<Cell<usize>>,
    qig_calls: Rc<Cell<usize>>,
    full_scan_calls: Rc<Cell<usize>>,
}

impl Graph for CountingGraph {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.quads_calls.set(self.quads_calls.get() + 1);
        if s.is_none() && p.is_none() && o.is_none() {
            self.full_scan_calls.set(self.full_scan_calls.get() + 1);
        }
        self.inner.quads(s, p, o)
    }

    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.qig_calls.set(self.qig_calls.get() + 1);
        if s.is_none() && p.is_none() && o.is_none() {
            self.full_scan_calls.set(self.full_scan_calls.get() + 1);
        }
        self.inner.quads_in_graph(g, s, p, o)
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        self.inner.named_graphs()
    }

    fn len(&self) -> usize {
        self.inner.len()
    }
}

struct CountingDataset {
    inner: MemoryDataset,
    quads_calls: Rc<Cell<usize>>,
    qig_calls: Rc<Cell<usize>>,
    full_scan_calls: Rc<Cell<usize>>,
}

impl Dataset for CountingDataset {
    type G = CountingGraph;
    type Tx = rena_storage::memory::MemoryTx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }

    fn default_graph(&self) -> Result<CountingGraph, StorageError> {
        Ok(CountingGraph {
            inner: self.inner.default_graph()?,
            quads_calls: self.quads_calls.clone(),
            qig_calls: self.qig_calls.clone(),
            full_scan_calls: self.full_scan_calls.clone(),
        })
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        self.inner.begin_write()
    }
}

fn select_counted(ds: &CountingDataset, sparql: &str, union: bool) -> Vec<Bindings> {
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    let cfg = ExecConfig {
        union_default: union,
        ..Default::default()
    };
    match execute_query_with_config(ds, &alg, &cfg).unwrap() {
        QueryResult::Select(rows) => rows,
        _ => panic!("非 SELECT"),
    }
}

// 覆盖:测试设计§2.2 SPQ-174（一次性物化计数锁：union 开态 3 模式 BGP 一次
// 查询内存储全扫恰 quads×1 + quads_in_graph×2（=命名图数）——旧行为每模式
// 各扫一遍（×3 放大，Debt #63 本源）；第二次独立查询再扫一轮（缓存查询级
// 生命周期，不跨查询残留）；关态对拍 = 每模式 1 次 quads、零 qig）
#[test]
fn spq174_union_view_materialized_once_per_query() {
    let ds = CountingDataset {
        inner: seed(),
        quads_calls: Rc::new(Cell::new(0)),
        qig_calls: Rc::new(Cell::new(0)),
        full_scan_calls: Rc::new(Cell::new(0)),
    };
    // union 开态 3 模式 BGP：视图构建一次（1×quads + 2×qig），三模式全命中缓存
    let rows = select_counted(
        &ds,
        "SELECT * WHERE { ?a ?b ?c . ?d ?e ?f . ?h ?i ?j }",
        true,
    );
    assert!(!rows.is_empty(), "3 模式自 join 有解");
    assert_eq!(
        ds.quads_calls.get(),
        1,
        "union 开态：默认图全扫恰 1 次（旧 = 每模式 1 次 ×3）"
    );
    assert_eq!(
        ds.qig_calls.get(),
        2,
        "union 开态：命名图段扫描恰 = 命名图数（旧 = ×3）"
    );
    // 第二次独立查询：新 ctx 缓存重建（查询级生命周期，不跨查询复用）
    let rows = select_counted(&ds, "SELECT ?s WHERE { ?s ?p ?o }", true);
    assert_eq!(rows.len(), 7, "视图 7 条去重三元组 = 7 行");
    assert_eq!(ds.quads_calls.get(), 2, "第二次查询再物化一轮");
    assert_eq!(ds.qig_calls.get(), 4, "第二次查询命名图段再扫一轮");
    // 关态对拍：不构建视图，单模式恰 1 次 quads、零 qig（多模式关态受
    // 嵌套循环右支逐行重扫放大——恰衬托开态缓存对重扫通路的消解）
    let rows = select_counted(&ds, "SELECT ?s WHERE { ?s ?p ?o }", false);
    assert_eq!(rows.len(), 3, "关态全自由 = 默认图 3 行");
    assert_eq!(ds.quads_calls.get(), 3, "关态单模式恰 1 次默认图扫描");
    assert_eq!(ds.qig_calls.get(), 4, "关态不触命名图段");
}

// 覆盖:测试设计§2.2 SPQ-174b（双轨路由锁，批 Q2 T7 对抗复审二次修订——bench
// Q2 复跑 mem 汇总 0.37→1.18 / disk 0.54→3.51 回归根因锚）：union 开态
// **任一绑定（s/p/o）的 BGP 扫描不建视图**（逐图过滤下推：恰 quads×1 + qig×2
// 过滤调用、无过滤 full_scan 零触）；**全自由扫描走视图**（full_scan = 1+2）；
// 路径求值（BFS 逐跳 s 绑定）恒走视图（Debt #63 G 因子面不回摆——锚定
// :next+ 闭包触 full_scan 恰一轮）
#[test]
fn spq174b_dual_route_s_bound_no_view_build() {
    let ds = CountingDataset {
        inner: seed(),
        quads_calls: Rc::new(Cell::new(0)),
        qig_calls: Rc::new(Cell::new(0)),
        full_scan_calls: Rc::new(Cell::new(0)),
    };
    // ① BGP s 绑定：逐图点查路由，零全扫（视图不建）
    let rows = select_counted(&ds, "SELECT ?o WHERE { <http://ex/s1> ?p ?o }", true);
    assert_eq!(rows.len(), 1, "s 绑定跨图去重恰 1 行");
    assert_eq!(ds.quads_calls.get(), 1, "默认图点查 1 次");
    assert_eq!(ds.qig_calls.get(), 2, "命名图点查 2 次");
    assert_eq!(ds.full_scan_calls.get(), 0, "s 绑定单发不触全扫/不建视图");
    // ② 同查询再发 s 绑定（新 ctx）：仍不建视图（视图非跨查询共享）
    let _ = select_counted(&ds, "SELECT ?o WHERE { <http://ex/s2> ?p ?o }", true);
    assert_eq!(ds.full_scan_calls.get(), 0, "二次 s 绑定查询仍零全扫");
    // ②b p 绑定 s 自由（q15/q17 形态——bench 回归实证面）：逐图过滤下推，不建视图
    let rows = select_counted(&ds, "SELECT ?s WHERE { ?s <http://ex/p1> ?o }", true);
    assert_eq!(rows.len(), 2, "p 绑定 2 行");
    assert_eq!(ds.full_scan_calls.get(), 0, "p 绑定过滤下推不触无过滤全扫");
    // ③ BFS 锚定闭包：恒走视图（逐跳高频访问面——G 因子消解通路）
    let rows = select_counted(
        &ds,
        "SELECT ?x WHERE { <http://ex/a> <http://ex/next>+ ?x }",
        true,
    );
    assert_eq!(rows.len(), 3, "跨图闭包 3 行");
    assert_eq!(
        ds.full_scan_calls.get(),
        3,
        "BFS 建视图恰一轮全扫（1 默认 + 2 命名），逐跳命中 by_s"
    );
    // ④ 混合形态：s 自由模式触发建视图后，同查询后续 s 自由访问命中缓存
    let before = ds.full_scan_calls.get();
    let _ = select_counted(&ds, "SELECT * WHERE { ?a ?b ?c . ?d ?e ?f }", true);
    assert_eq!(
        ds.full_scan_calls.get() - before,
        3,
        "s 自由 BGP 建视图恰一轮"
    );
}

// 覆盖:测试设计§2.2 SPQ-171 补面（GRAPH 子句语义不受视图缓存影响：GRAPH <g>
// 仍只扫 g——union 视图只承接默认图读视图 chokepoint）
#[test]
fn spq171b_graph_clause_unaffected() {
    let ds = seed();
    let rows = select_union(
        &ds,
        "SELECT ?s WHERE { GRAPH <http://ex/g1> { ?s ?p ?o } }",
        true,
    );
    assert_eq!(
        sorted_col(&rows, "s"),
        ["http://ex/b", "http://ex/s1", "http://ex/s3"],
        "GRAPH <g1> 语义不变"
    );
    // GRAPH ?g 枚举同口径
    let rows = select_union(&ds, "SELECT ?s WHERE { GRAPH ?g { ?s ?p ?o } }", true);
    assert_eq!(
        sorted_col(&rows, "s"),
        [
            "http://ex/b",
            "http://ex/c",
            "http://ex/s1",
            "http://ex/s3",
            "http://ex/s4"
        ],
        "GRAPH ?g 枚举语义不变"
    );
}

/// 关态路径不经视图（execute_query 默认配置 = union 关态语义锚，批 I 双门禁
/// 回归底盘补锁）
#[test]
fn spq171c_default_off_baseline() {
    let ds = seed();
    let q = parse_query("SELECT ?s WHERE { ?s ?p ?o }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    match execute_query(&ds, &alg).unwrap() {
        QueryResult::Select(rows) => {
            assert_eq!(
                sorted_col(&rows, "s"),
                ["http://ex/a", "http://ex/s1", "http://ex/s2"],
                "关态基线 = 默认图 3 行"
            );
        }
        _ => panic!("非 SELECT"),
    }
}
