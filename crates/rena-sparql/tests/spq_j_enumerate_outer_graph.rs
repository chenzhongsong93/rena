//! 批 J T5 评审 M-1：GraphName::Enumerate 外层 GRAPH ?g 绑定回填（§18.2.2.6）
//!
//! 语义：SPARQL 1.1 §18.2.2.6 `eval(GRAPH var(P), D) = { μ ∪ {var:i} | i∈D,
//! μ∈eval(P, D[G(i)]) }`——子查询投影裁剪 ?g 时**内层** ?g 按自由变量匹配
//! （M-4 作用域隔离，sq03 锚），但**外层** ?g 仍须在 GRAPH 边界补绑 μ∪{?g→i}。
//! 修复机制：Enumerate 扫描以隐藏变量（`__g_<var>`）携带逐图图名（内层自由
//! 变量匹配不被预绑定干扰），隐藏变量经子查询内层 Project 追加保留（plan 期），
//! GRAPH 边界 BackfillGraphVar 算子改名回填到外层 ?g 并移除隐藏变量。
//!
//! 红绿证据（`cargo test -p rena-sparql --test spq_j_enumerate_outer_graph`）：
//!   红（2026-08-11，修复前 HEAD a70728a）：
//!     spq_j_outer_graph_form1_binding_set —— 失败：?g 未回填，绑定集 {}（期望
//!       {urn:g1, urn:g2}；行仅含 ?x，实测 4 行 [{a},{c},{d2},{d2}]）
//!     spq_j_outer_graph_form2_join_name —— 失败：?g 未绑定 → 与默认图命名三元组
//!       无共享变量交叉连接 4 行（含 d2×2 乱配；期望 2 行 {a,c}×?g=g1）
//!     spq_j_outer_graph_form3_filter_graph —— 失败：?g 未绑定 →
//!       FILTER(?g = <urn:g1>) 值类型错误行被滤 0 行（期望 2 行 {a,c}）
//!   绿（2026-08-11，M-1 修复后）：三形态全绿 + sq02/sq03 回归锚（投影 `*` 预绑定
//!     保 join 语义 / 裁剪保自由变量语义）保持——test result: ok. 5 passed。
//!
//! 批 J 终审深审 M-1 闭环（2026-08-13）：`__g_<v>` 隐藏变量与用户变量碰撞面——
//! 用户查询可构造 `?__g_g` 等 `__` 起首变量（read_ident 字符集含 `_`），会被
//! subquery_graph 改名进图身份回填隐藏变量 → 静默错结果；parser.rs parse_var
//! 现解析期拒绝 `__` 起首变量名（400，`__` 前缀成为引擎内部保留命名空间——
//! `__t9having_*`/`__t9anon_*`/`__g_*` 均不经用户输入，碰撞不可达）。
//! 深审三形态（下 spq_j_hidden_var_*_rejected）在 parser 拒绝后不可达 →
//! 静默损坏面关闭。全仓语料扫描（W3C 1.1/1.2 + SHACL + 内部叙事语料）零命中
//! `?__` 用户变量，收口零豁免。
//!
//! 环境：无 HTTP 面（MemoryDataset 进程内直测），无需 NO_PROXY；
//! 批次 base commit：2ca91c2。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, Bindings, QueryResult};
use rena_sparql::parse_update;
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::BTreeSet;

const P: &str = "http://e/p";
const G1: &str = "urn:g1";
const G2: &str = "urn:g2";
const NAME: &str = "http://e/name";

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

/// 命名图插入辅助（q.g = Some(图名)）
fn insert_graph(ds: &MemoryDataset, g: &str, s: &str, p: &str, o: &str) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        s: nn(s),
        p: NamedNode::new(p),
        o: nn(o),
        g: Some(NamedNode::new(g)),
    })
    .unwrap();
    tx.commit().unwrap();
}

/// 默认图插入辅助（字面量宾语形态：形态 2 命名三元组 "G1"）
fn insert_lit(ds: &MemoryDataset, s: &str, p: &str, o: &str) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        s: nn(s),
        p: NamedNode::new(p),
        o: Term::Literal(Literal {
            lexical: o.into(),
            datatype: None,
            lang: None,

            dir: None,
        }),
        g: None,
    })
    .unwrap();
    tx.commit().unwrap();
}

/// 查询执行辅助：parse + translate + execute_query，失败即 panic（断言上下文）
fn run_query(ds: &MemoryDataset, query: &str) -> QueryResult {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_query(ds, &alg).unwrap()
}

/// SELECT 行断言辅助
fn rows_of(res: &QueryResult) -> &[Bindings] {
    match res {
        QueryResult::Select(rows) => rows,
        _ => panic!("expected Select"),
    }
}

/// 变量取值集断言辅助（去重集合比较，不依赖行序）
fn assert_var_set(rows: &[Bindings], var: &str, expected: &[&str]) {
    let got: BTreeSet<String> = rows.iter().filter_map(|r| r.get(var).map(tval)).collect();
    let want: BTreeSet<String> = expected.iter().map(|s| s.to_string()).collect();
    assert_eq!(got, want, "变量 ?{var} 绑定集不符，行: {rows:?}");
}

/// 变量取值提取辅助（Term → 字符串；NamedNode 取 IRI，Literal 取词法）
fn tval(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::Literal(l) => l.lexical.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Triple(_) => "<<triple>>".to_string(),
    }
}

/// 夹具（见文件头注释）：默认图 = {<urn:g1> :name "G1"}；
/// urn:g1 = { :a :p :x1, :c :p <urn:g1> }；urn:g2 = { :d2 :p :y1, :d2 :p <urn:g2> }。
/// 说明：g1/g2 内各含一条「宾语 = 本图 IRI」的 quad（sq02 回归锚的预绑定匹配面），
/// :c 行同时是 sq03 自由变量锚的普通宾语匹配面。
fn fixture() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    // 默认图：命名三元组（形态 2 外层 join 用；仅 g1 被命名为 "G1"）
    insert_lit(&ds, G1, NAME, "G1");
    // urn:g1
    insert_graph(&ds, G1, "http://e/a", P, "http://e/x1");
    insert_graph(&ds, G1, "http://e/c", P, G1);
    // urn:g2
    insert_graph(&ds, G2, "http://e/d2", P, "http://e/y1");
    insert_graph(&ds, G2, "http://e/d2", P, G2);
    ds
}

// ===========================================================================
// —— M-1 三探针形态（红步 FAIL → 绿步转绿）——
// ===========================================================================

// 覆盖:M-1 形态 1——`SELECT ?x ?g WHERE { GRAPH ?g { {SELECT ?x WHERE {?x ?p ?g}} } }`
// 外层 ?g 绑定集 = {urn:g1, urn:g2}（修复前 Enumerate 不携带图名 → ?g 绑定集 {}）
#[test]
fn spq_j_outer_graph_form1_binding_set() {
    let ds = fixture();
    let res = run_query(
        &ds,
        "SELECT ?x ?g WHERE { GRAPH ?g { {SELECT ?x WHERE {?x ?p ?g}} } }",
    );
    let rows = rows_of(&res);
    // 每图主语各一行：g1→{a,c}、g2→{d2}；?g 逐图回填
    assert_var_set(rows, "g", &[G1, G2]);
    assert_var_set(rows, "x", &["http://e/a", "http://e/c", "http://e/d2"]);
    // 逐行 ?g 必须等于该行 ?x 所在图的图名（g1 行 ?g=g1，g2 行 ?g=g2）
    for r in rows {
        let x = r.get("x").map(tval).unwrap();
        let g = r.get("g").map(tval).unwrap();
        let expect = if x == "http://e/d2" { G2 } else { G1 };
        assert_eq!(g, expect, "?g 须按行回填所在图名，行: {r:?}");
    }
}

// 覆盖:M-1 形态 2——外层 join `?g <http://e/name> "G1"` 只保留命名图 g1 的行：
// {a,c} 2 行（修复前 ?g 未绑定 → 与右支无共享变量交叉连接，3 行含 d2 乱配）
#[test]
fn spq_j_outer_graph_form2_join_name() {
    let ds = fixture();
    let res = run_query(
        &ds,
        "SELECT ?x ?g WHERE {
           GRAPH ?g { {SELECT ?x WHERE {?x ?p ?g}} }
           ?g <http://e/name> \"G1\"
         }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 2, "仅 g1（被命名 G1）的行应保留，实际 {rows:?}");
    assert_var_set(rows, "x", &["http://e/a", "http://e/c"]);
    for r in rows {
        assert_eq!(
            r.get("g").map(tval),
            Some(G1.to_string()),
            "join 后 ?g 应为 g1，行: {r:?}"
        );
    }
}

// 覆盖:M-1 形态 3——外层 `FILTER(?g = <urn:g1>)` 只保留 g1 行：{a,c} 2 行
//（修复前 ?g 未绑定 → FILTER 值类型错误行被滤 → 0 行）
#[test]
fn spq_j_outer_graph_form3_filter_graph() {
    let ds = fixture();
    let res = run_query(
        &ds,
        "SELECT ?x WHERE {
           GRAPH ?g { {SELECT ?x WHERE {?x ?p ?g}} }
           FILTER(?g = <urn:g1>)
         }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 2, "仅 g1 行应保留，实际 {rows:?}");
    assert_var_set(rows, "x", &["http://e/a", "http://e/c"]);
}

// ===========================================================================
// —— 回归锚（M-4 语义保持：sq02/sq03 W3C 锚形态，两者外层均不用 ?g）——
// ===========================================================================

// 覆盖:sq02 形态回归——投影含 `*`（隐式暴露图变量）→ 预绑定 join 语义：
// 内层 ?g 按对象位一致性匹配（宾语 = 图 IRI 的 quad），外层 ?g 仍由扫描侧绑定
#[test]
fn spq_j_outer_graph_sq02_star_prebound_anchor() {
    let ds = fixture();
    let res = run_query(
        &ds,
        "SELECT ?x ?p WHERE { GRAPH ?g { {SELECT * WHERE {?x ?p ?g}} } }",
    );
    let rows = rows_of(&res);
    // g1 内宾语=urn:g1 的 quad :c :p <urn:g1>；g2 内 :d2 :p <urn:g2> —— 预绑定各 1 行
    assert_eq!(rows.len(), 2, "sq02 形态预绑定应 2 行，实际 {rows:?}");
    assert_var_set(rows, "x", &["http://e/c", "http://e/d2"]);
}

// 覆盖:sq03 形态回归——投影裁剪 ?g → 自由变量语义（不预绑定，按对象位任意匹配）：
// 内层 ?g 不参与一致性过滤（g1 的 :a :p :x1 宾语 x1 ≠ 任何图 IRI 也命中），
// 外层不投影 ?g 时绑定集变化不可见 → 结果保持 M-4 状态。
// 行数 4 = 每图全部 quad 主语：g1→{a,c}、g2→{d2,d2}（g2 两 quad 各产一行，
// 自由变量 ?g 不合并——与 W3C sq03 同构：其数据每图单 quad）
#[test]
fn spq_j_outer_graph_sq03_cut_freevar_anchor() {
    let ds = fixture();
    let res = run_query(
        &ds,
        "SELECT ?x WHERE { GRAPH ?g { {SELECT ?x WHERE {?x ?p ?g}} } }",
    );
    let rows = rows_of(&res);
    assert_eq!(
        rows.len(),
        4,
        "sq03 形态应 4 行（g2 双 quad），实际 {rows:?}"
    );
    assert_var_set(rows, "x", &["http://e/a", "http://e/c", "http://e/d2"]);
}

// ===========================================================================
// —— 批 J 终审深审 M-1 闭环：`__` 起首用户变量解析期拒绝（400）——
//    深审三形态（本文件头注释）在 parser 拒绝后不可达 → 静默损坏面关闭。
//    全仓语料零命中 `?__` 变量（W3C 1.1/1.2 + SHACL + 内部叙事语料实测），
//    收口零豁免。
// ===========================================================================

/// 简单形态：用户变量名 `?__g_g`（与子查询图身份回填隐藏变量 `__g_<v>` 同名
/// 候选）→ Parse 拒（HTTP 400 语义）
#[test]
fn spq_j_hidden_var_double_underscore_rejected() {
    let err = parse_query("SELECT ?__g_g WHERE { ?s ?p ?o }")
        .expect_err("?__g_g 应 Parse 拒：__ 前缀为引擎内部保留命名空间");
    assert!(
        err.to_string().contains("reserved"),
        "报错应指向 __ 保留命名空间，实际：{err}"
    );
}

/// 简单形态：`?__t9having_0`（与 HAVING 聚合脱糖 fresh 名 `__t9having_N` 同族）
/// → Parse 拒
#[test]
fn spq_j_hidden_var_having_gensym_rejected() {
    let err = parse_query("SELECT ?x ?__t9having_0 WHERE { ?s ?p ?o }")
        .expect_err("?__t9having_0 应 Parse 拒：__ 前缀保留命名空间");
    assert!(
        err.to_string().contains("reserved"),
        "报错应指向 __ 保留命名空间，实际：{err}"
    );
}

/// 深审三形态（M-1 静默损坏原面，全部经 parser 拒绝 → 执行不可达）：
/// ① 投影 + GRAPH 外层形态；② 子查询内投影重命名形态；③ BIND 目标形态。
#[test]
fn spq_j_hidden_var_three_forms_all_rejected() {
    // ① 投影位 `?__g_g`：SELECT ?x ?__g_g ?g WHERE { GRAPH ?g { {SELECT ?x ...} } }
    assert!(
        parse_query("SELECT ?x ?__g_g ?g WHERE { GRAPH ?g { { SELECT ?x WHERE { ?x ?p ?o } } } }")
            .is_err(),
        "形态①投影位 ?__g_g 应拒"
    );
    // ② 子查询内 `(1 AS ?__g_g)` 投影目标
    assert!(
        parse_query(
            "SELECT ?x ?g WHERE { GRAPH ?g { { SELECT ?x (1 AS ?__g_g) WHERE { ?x ?p ?o } } } }"
        )
        .is_err(),
        "形态②子查询 AS 目标 ?__g_g 应拒"
    );
    // ③ BIND 目标位
    assert!(
        parse_query("SELECT ?x WHERE { ?s ?p ?o . BIND(1 AS ?__g_g) }").is_err(),
        "形态③BIND 目标 ?__g_g 应拒"
    );
    // update 侧 WHERE 同口径（parse_update 经同一 parse_var）
    assert!(
        parse_update("DELETE WHERE { ?s ?p ?__g_g }").is_err(),
        "update 侧 WHERE 变量 ?__g_g 应同拒"
    );
}

/// 正例锁：正常变量 `?x`（及单下划线 `?_x`）不受影响——拒绝面只收 `__` 双下划线起首
#[test]
fn spq_j_hidden_var_normal_vars_unaffected() {
    assert!(
        parse_query("SELECT ?x WHERE { ?x ?p ?o }").is_ok(),
        "普通变量 ?x 应放行"
    );
    assert!(
        parse_query("SELECT ?_x WHERE { ?_x ?p ?o }").is_ok(),
        "单下划线起首 ?_x 应放行（非保留前缀）"
    );
}
