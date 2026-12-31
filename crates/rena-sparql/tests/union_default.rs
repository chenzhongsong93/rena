//! 批 I T2：unionDefaultGraph 数据集级开关（ADR-I1）库级三态语义测试。
//!
//! 覆盖:ADR-I1 三态（测试设计§4.2 E2E-010 语义对齐前置）——
//!   关（默认）= 无 GRAPH 的 BGP 只匹默认图（标准 SPARQL 语义，回归底盘）；
//!   开 = 无 GRAPH 的 BGP 在「默认图 ∪ 全部命名图」上匹配，同 (s,p,o) 去重；
//!   GRAPH 子句与写语义不变（GRAPH <g> 只扫 g；GRAPH ?g 逐图绑定枚举命名图；
//!   INSERT 不带 GRAPH 仍写默认图，delete/update 不经 union 视图）。
//!
//! 夹具（批 I 计划 T2 Step1 钉死，p = http://e/p）：
//!   默认图    = { D, N1 }        （N1 与 g1/g2 同 (s,p,o)，作跨图重复源）
//!   urn:t2:g1 = { N1 }
//!   urn:t2:g2 = { N2, N1 }
//!   D=(http://e/d, p, http://e/od)  N1=(http://e/n1, p, http://e/on1)
//!   N2=(http://e/n2, p, http://e/on2)
//! 期望：关态裸 BGP 2 行 {D,N1}；开态裸 BGP 3 行 {D,N1,N2}（N1 去重）。
//!
//! path.rs 同点扩展锁（批 I 计划 T2 绿步骤 checklist 第 1 项实读结论）：
//! PathScan 经 GraphName::Default 分派（path.rs L39 → GraphSel::Default →
//! quads_of L171 取 ctx.graph.quads），故 union 视图必须同点扩展到 quads_of；
//! case `union_default_on_matches_default_plus_named` 内含 p* 路径断言钉死
//! 该扩展（漏改 path.rs 时该断言转红）。
//!
//! 运行前置：无 HTTP 面（MemoryDataset 进程内直测），无需 NO_PROXY。
//!
//! TDD 红/绿证据（命令：`cargo test -p rena-sparql --test union_default`）：
//!   红（2026-08-03，实现前）：编译期 E0432——
//!     unresolved imports `rena_sparql::exec::execute_query_with_config`,
//!     `rena_sparql::exec::ExecConfig`：no `ExecConfig` in `exec` /
//!     no `execute_query_with_config` in `exec`（tests/union_default.rs:31:25，
//!     error: could not compile `rena-sparql` (test "union_default")）
//!   绿（2026-08-03，ExecConfig/ExecCtx.union_default + execute_scan Default
//!   分支并集扩展 + path.rs quads_of 同点扩展落地后）：9 用例全 ok——
//!     test result: ok. 9 passed; 0 failed; 0 ignored;
//!     0 measured; 0 filtered out; finished in 0.00s

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query_with_config, Bindings, ExecConfig, QueryResult};
use rena_sparql::parser::parse_query;
use rena_sparql::{parse_update, update::execute_update};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::BTreeSet;

/// 开关常量：开
const ON: ExecConfig = ExecConfig {
    union_default: true,
    // 批 N T1：prebound 委托通路字段，本文件不涉 = None（const 构造 Only None 可）
    prebound: None,
    // 批 R T6-A3：自定义函数钩字段，本文件不涉 = None
    custom_fn: None,
    embedding_index: None,
    score_registry: None,
    stats: None,
    score_stats_sink: None,
    score_cache_probe: None,
    service_executor: None,
    disable_wcoj: false,
};
/// 开关常量：关（默认，等价 ExecConfig::default()）
const OFF: ExecConfig = ExecConfig {
    union_default: false,
    prebound: None,
    custom_fn: None,
    embedding_index: None,
    score_registry: None,
    stats: None,
    score_stats_sink: None,
    score_cache_probe: None,
    service_executor: None,
    disable_wcoj: false,
};

const P: &str = "http://e/p";
const D_S: &str = "http://e/d";
const D_O: &str = "http://e/od";
const N1_S: &str = "http://e/n1";
const N1_O: &str = "http://e/on1";
const N2_S: &str = "http://e/n2";
const N2_O: &str = "http://e/on2";
const G1: &str = "urn:t2:g1";
const G2: &str = "urn:t2:g2";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn t(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

/// 夹具装配（见文件头注释）：默认图 {D,N1} / g1 {N1} / g2 {N2,N1}
fn fixture() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let p = nn(P);
        // 默认图：D + 重复源 N1
        for (s, o) in [(D_S, D_O), (N1_S, N1_O)] {
            tx.insert(&Quad {
                s: t(s),
                p: p.clone(),
                o: t(o),
                g: None,
            })
            .unwrap();
        }
        // g1：N1（重复源）
        tx.insert(&Quad {
            s: t(N1_S),
            p: p.clone(),
            o: t(N1_O),
            g: Some(nn(G1)),
        })
        .unwrap();
        // g2：N2 + 重复源 N1
        for (s, o) in [(N2_S, N2_O), (N1_S, N1_O)] {
            tx.insert(&Quad {
                s: t(s),
                p: p.clone(),
                o: t(o),
                g: Some(nn(G2)),
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds
}

/// SELECT 求值统一入口：解析 → 翻译 → 带开关配置执行，取 Select 绑定行
fn select_rows(ds: &MemoryDataset, sparql: &str, cfg: &ExecConfig) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse_query");
    let alg = algebra::translate(&q).expect("algebra::translate");
    match execute_query_with_config(ds, &alg, cfg).expect("execute_query_with_config") {
        QueryResult::Select(rows) => rows,
        other => panic!("SELECT 应回 Select 形态：{other:?}"),
    }
}

/// 绑定行 → (s,p,o) 三元组集合（排序无关比较）
fn spo_set(rows: &[Bindings]) -> BTreeSet<(Term, Term, Term)> {
    rows.iter()
        .map(|r| (r["s"].clone(), r["p"].clone(), r["o"].clone()))
        .collect()
}

fn triple(s: &str, o: &str) -> (Term, Term, Term) {
    (t(s), t(P), t(o))
}

const BARE: &str = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";

// 覆盖:ADR-I1 三态——关（默认）：无 GRAPH 的 BGP 只匹默认图
// （标准 SPARQL 回归底盘；红：ExecConfig/execute_query_with_config API 不存在）
#[test]
fn union_default_off_matches_default_only() {
    let ds = fixture();
    let rows = select_rows(&ds, BARE, &OFF);
    let set = spo_set(&rows);
    assert_eq!(rows.len(), 2, "关态裸 BGP 应只匹默认图 2 三元组");
    assert_eq!(
        set,
        BTreeSet::from([triple(D_S, D_O), triple(N1_S, N1_O)]),
        "关态只见默认图 D+N1，不得见命名图 N2"
    );
}

// 覆盖:ADR-I1 三态——开：无 GRAPH 的 BGP 在「默认图 ∪ 全命名图」匹配（去重后
// 3 行 {D,N1,N2}）。附 path.rs 同点扩展锁：p* 路径求值亦须在并集视图
// （漏改 path.rs quads_of 时 N2 相关路径行缺失，断言转红）
#[test]
fn union_default_on_matches_default_plus_named() {
    let ds = fixture();
    let rows = select_rows(&ds, BARE, &ON);
    let set = spo_set(&rows);
    assert_eq!(rows.len(), 3, "开态裸 BGP 应为并集去重后 3 行");
    assert_eq!(
        set,
        BTreeSet::from([triple(D_S, D_O), triple(N1_S, N1_O), triple(N2_S, N2_O)]),
        "开态应命中默认图 D + 命名图 N1/N2（N1 跨图去重）"
    );

    // path.rs 同点扩展锁：ZeroOrMore 路径在并集视图上求值——
    // 并集节点 {d,od,n1,on1,n2,on2} 零长自对 6 + 一跳边 3 = 9 行；
    // 关键判别：仅命名图 g2 存在的 (n2,p,on2) 必须被路径扫到
    let path_rows = select_rows(&ds, "SELECT ?s ?o WHERE { ?s <http://e/p>* ?o }", &ON);
    let path_set: BTreeSet<(Term, Term)> = path_rows
        .iter()
        .map(|r| (r["s"].clone(), r["o"].clone()))
        .collect();
    assert_eq!(
        path_rows.len(),
        9,
        "开态 p* 路径应为并集上 9 行（6 零长自对 + 3 一跳）"
    );
    assert!(
        path_set.contains(&(t(N2_S), t(N2_O))),
        "path.rs 未同点扩展：命名图独有三元组 N2 未进入路径求值"
    );
}

// 覆盖:ADR-I1 三态——开：同 (s,p,o) 跨多图只出现一次（见前去重）
#[test]
fn union_default_on_dedup_same_triple_in_multi_graphs() {
    let ds = fixture();
    let rows = select_rows(&ds, BARE, &ON);
    let n1_rows = rows
        .iter()
        .filter(|r| r["s"] == t(N1_S) && r["p"] == t(P) && r["o"] == t(N1_O))
        .count();
    assert_eq!(
        n1_rows, 1,
        "N1 存于默认图+g1+g2 三处，并集匹配去重后应仅 1 行"
    );
}

// 覆盖:ADR-I1 三态——开：默认图独有三元组仍命中（口径锚，ADR-I1 注记：
// rena 口径 = 默认 ∪ 命名，与 Jena「并集即默认」在默认图为空的语料上等价，
// 但默认图非空时 rena 口径保留默认图内容，本用例钉死该差异面）
#[test]
fn union_default_on_includes_default_graph() {
    let ds = fixture();
    let rows = select_rows(&ds, "SELECT ?o WHERE { <http://e/d> <http://e/p> ?o }", &ON);
    assert_eq!(
        rows.len(),
        1,
        "D 仅存于默认图，开态仍须命中（口径含默认图）"
    );
    assert_eq!(rows[0]["o"], t(D_O));
}

// 覆盖:ADR-I1 三态——开：GRAPH <g1> 语义不变，仍只扫 g1（不被并集扩张）
#[test]
fn union_default_graph_clause_unaffected() {
    let ds = fixture();
    let rows = select_rows(
        &ds,
        "SELECT ?s ?p ?o WHERE { GRAPH <urn:t2:g1> { ?s ?p ?o } }",
        &ON,
    );
    assert_eq!(rows.len(), 1, "GRAPH <g1> 应只匹 g1 内 1 三元组");
    assert_eq!(spo_set(&rows), BTreeSet::from([triple(N1_S, N1_O)]));
}

// 覆盖:ADR-I1 三态——开：GRAPH ?g 仍逐图绑定枚举命名图（g1{N1}+g2{N2,N1}=3 行，
// 每行 ?g 均绑定，且不出默认图独有的 D 行——并集视图不污染 GRAPH 变量枚举）
#[test]
fn union_default_graph_variable_unaffected() {
    let ds = fixture();
    let rows = select_rows(
        &ds,
        "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }",
        &ON,
    );
    assert_eq!(rows.len(), 3, "GRAPH ?g 应枚举命名图得 3 行");
    assert!(
        rows.iter().all(|r| r.contains_key("g")),
        "GRAPH ?g 每行须绑定图变量"
    );
    let g1_rows = rows.iter().filter(|r| r["g"] == t(G1)).count();
    let g2_rows = rows.iter().filter(|r| r["g"] == t(G2)).count();
    assert_eq!((g1_rows, g2_rows), (1, 2), "?g 应按图逐行绑定 g1/g2");
    assert!(
        !rows.iter().any(|r| r["s"] == t(D_S)),
        "GRAPH ?g 不得出默认图行（D 仅存于默认图）"
    );
}

// 覆盖:ADR-I1 三态——写语义不变：INSERT DATA 不带 GRAPH 仍落默认图。
// 钉法：写入 W 后关态裸 BGP 见 3 行 {D,N1,W}（W 在默认图——关态可见即铁证），
// 开态见 4 行 {D,N1,N2,W}；命名图内容不变（GRAPH ?g 仍 3 行，W 不串图）
#[test]
fn union_default_write_semantics_unchanged() {
    let ds = fixture();
    let upd = parse_update("INSERT DATA { <http://e/w> <http://e/p> <http://e/ow> }")
        .expect("parse_update");
    execute_update(&ds, &upd).expect("execute_update");

    let off_rows = select_rows(&ds, BARE, &OFF);
    assert_eq!(
        spo_set(&off_rows),
        BTreeSet::from([
            triple(D_S, D_O),
            triple(N1_S, N1_O),
            triple("http://e/w", "http://e/ow")
        ]),
        "INSERT 后关态裸 BGP 应见默认图 3 行（W 落默认图，写语义不变）"
    );
    let on_rows = select_rows(&ds, BARE, &ON);
    assert_eq!(on_rows.len(), 4, "INSERT 后开态裸 BGP 应见并集 4 行");
    let g_rows = select_rows(
        &ds,
        "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }",
        &ON,
    );
    assert_eq!(g_rows.len(), 3, "W 不得串入命名图（GRAPH ?g 仍 3 行）");
}

// 覆盖:ADR-I1 三态——边界：无命名图时 开==关（兄弟消耗型：空集消耗开关分支，
// 防「named_graphs 为空时循环未执行」类实现缺陷静默通过其它用例）
#[test]
fn union_default_empty_named_graphs_equals_off() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            s: t(D_S),
            p: nn(P),
            o: t(D_O),
            g: None,
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let on = select_rows(&ds, BARE, &ON);
    let off = select_rows(&ds, BARE, &OFF);
    assert_eq!(on.len(), 1, "无命名图时开态应仅默认图 1 行");
    assert_eq!(
        spo_set(&on),
        spo_set(&off),
        "无命名图时开态结果应与关态逐字一致"
    );
}

// 覆盖:ADR-I1 三态——兄弟顺序消耗型（轮·之十九方法论）：同一数据集
// 关→开→关三次求值各自正确，开关状态不残留（ExecConfig 纯请求期参数，
// 无污染执行器/存储共享状态的暗道）
#[test]
fn union_default_toggle_sequence() {
    let ds = fixture();
    assert_eq!(select_rows(&ds, BARE, &OFF).len(), 2, "① 关：默认图 2 行");
    assert_eq!(select_rows(&ds, BARE, &ON).len(), 3, "② 开：并集 3 行");
    assert_eq!(
        select_rows(&ds, BARE, &OFF).len(),
        2,
        "③ 复关：应回 2 行（开关不残留）"
    );
}
