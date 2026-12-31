//! 批 J T3：NegatedPropertySet 5 条 + FROM/USING 4 条关联测试（P1-J T3，ADR-J5）
//!
//! 红绿证据：红步 = spq_j_nps_simple（nps_a 锚）/ spq_j_nps_inverse（nps_a_inverse +
//! nps_inverse 锚）/ spq_j_nps_direct_and_inverse（nps_direct_and_inverse 锚）/
//! spq_j_nps_traversal_combined（pp10 锚）五条在实现前 FAIL（parse_path_primary 无
//! `!` 分支，`!a`/`!^a`/`!(...)` 解析即拒——Parse 错 panic）；
//! spq_j_from_default_used（FROM <g> 默认图重定向）在实现前 FAIL（execute_algebra_full
//! 从不读 alg.dataset，FROM 被忽略 → 在真实默认图上求值，期望行不出现）；
//! spq_j_from_named_used（FROM NAMED 限定命名图枚举）实现前 FAIL（GRAPH ?g 枚举
//! 存储全部命名图 → 多出被排除图行）；spq_j_from_override_union（ADR-J5 override 锁）
//! 实现前 FAIL（unionDefaultGraph 开 + FROM 显式时 union 视图仍生效 → 期望行数不符）；
//! spq_j_using_multi_graph / spq_j_using_named 实现前 FAIL（eval_where 多 USING /
//! USING NAMED → Unsupported 错误 panic）。
//! spq_j_with_using_coexist（T3 双审 B I-1 修正锚）实现前 FAIL（eval_where WITH 分支
//! 优先 → WHERE 在 g1 上求值，g1 增 (x1,"ins")，与 SPARQL 1.1 Update §3.1.3「USING/
//! USING NAMED 存在时 WITH 在 WHERE 求值中被忽略」相悖）；修正后 USING 分支先判 →
//! WHERE 读面 = USING 数据集 g2，g1 增 (x2,"ins")（模板目标始终 WITH）。
//! 回归锁 = spq_j_from_exists_active_graph（T2 exists03 锚 + T3 FROM 交互：FROM 显式
//! 数据集下 GRAPH <g> 内 EXISTS 活动图仍按 GRAPH 子句求值；改造前即 PASS，防 T3
//! 数据集重定向破坏 T2 活动图传播，不提供红证据——I-2 红步与锁分列口径）。
//! 提交锚（T3 双审 B I-2，改造前即 PASS 的语义锁定）：
//! spq_j_nps_in_exists（NPS 在 EXISTS 内——外层行代入后 NPS 求值，对照 §18.5.1
//! eval(Path(X,path,Y)) 与 §18.6 substitute）与 spq_j_nps_in_graph_var（NPS 在
//! GRAPH ?g 内——FROM NAMED 限定枚举，NPS 逐图求值）。
//!
//! ## NPS 语义（SPARQL 1.1 §18.5 + §18.2.2.4 翻译表定稿）
//!
//! `!(iri1|...|irin)` → NPS({...})：图中 (s,p,o) 且 p ∉ 直向集；
//! `!(^iri1|...|^irin)` → inv(NPS({...}))：图中 (o,p,s) 且 p ∉ 逆向集（逆方向排除）；
//! 混合形态 → alt(NPS(direct), inv(NPS(inverse))) 两侧并集；`a` = rdf:type。
//! W3C 五条（nps_a / nps_a_inverse / nps_direct_and_inverse / nps_inverse / pp10）
//! 逐条锚定，见各测试注释。
//!
//! ## FROM/USING 语义（批 J T3，ADR-J5）
//!
//! 查询级 FROM/FROM NAMED、更新级 USING/USING NAMED 显式数据选择**覆盖**数据集级
//! unionDefaultGraph 开关（有显式 dataset 时 union 不叠加）；FROM <g> 默认图读视图
//! = g 图（多 FROM 并集）；FROM NAMED 限定命名图枚举与 GRAPH 子句可达图集；
//! USING 单/多子句 = 默认图替换/并集（USING NAMED = 命名图集替换），INSERT/DELETE
//! 模板目标（无 GRAPH 时默认图）不受 USING 影响；WITH 与 USING 共存时 USING 胜出
//! （SPARQL 1.1 Update §3.1.3：USING/USING NAMED 存在时 WITH 对 WHERE 求值无效，
//! WITH 仅定 INSERT/DELETE 模板目标——spq_j_with_using_coexist 锚）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；批次 base commit：2ca91c2。
//!
//! 覆盖:W3C 套件 property-path#nps_a/nps_a_inverse/nps_direct_and_inverse/nps_inverse/pp10
//!      + construct#constructwhere04/delete#dawg-delete-using-02a/06a/basic-update#insert-using-01
//!      （T3 摘除 9 条豁免转绿）
//!      + ADR-J5（FROM override 优先于 unionDefaultGraph 锁测试钉死）
//!      + T3 双审 B I-1 修正锚（WITH×USING 共存，§3.1.3）
//!      + T3 双审 B I-2 提交锚（NPS×EXISTS / NPS×GRAPH ?g）
//!      + T2 exists03 交互回归锁（FROM 显式数据集下 EXISTS 活动图仍按 GRAPH 子句）

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{
    execute_query, execute_query_with_config, Bindings, ExecConfig, QueryResult,
};
use rena_sparql::parser::parse_query;
use rena_sparql::{parse_update, update::execute_update};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};

const P: &str = "http://example.org/p";

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

/// 默认图三元组插入辅助
fn insert(ds: &MemoryDataset, s: &str, p: &str, o: &str) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(nn(s), NamedNode::new(p), nn(o)))
        .unwrap();
    tx.commit().unwrap();
}

/// 命名图三元组插入辅助（q.g = Some(图名)）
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

/// 查询执行辅助：parse + translate + execute_query，失败即 panic（断言上下文）
fn run_query(ds: &MemoryDataset, query: &str) -> QueryResult {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_query(ds, &alg).unwrap()
}

/// 带执行配置的查询执行辅助（ADR-J5 override 锁：unionDefaultGraph 开）
fn run_query_cfg(ds: &MemoryDataset, query: &str, cfg: &ExecConfig) -> QueryResult {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    execute_query_with_config(ds, &alg, cfg).unwrap()
}

/// SELECT 行断言辅助
fn rows_of(res: &QueryResult) -> &[Bindings] {
    match res {
        QueryResult::Select(rows) => rows,
        _ => panic!("expected Select"),
    }
}

/// 行内 Term 值提取（IRI）
fn tval(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::Literal(l) => l.lexical.clone(),
        other => panic!("应为 IRI/字面量: {other:?}"),
    }
}

/// 默认图三元组清单（(s,p,o) 三元组串）断言辅助
fn default_triples(ds: &MemoryDataset) -> Vec<(String, String, String)> {
    let g = ds.default_graph().unwrap();
    let mut out: Vec<(String, String, String)> = g
        .quads(None, None, None)
        .map(|q| (tval(&q.s), q.p.0.clone(), tval(&q.o)))
        .collect();
    out.sort();
    out
}

/// 命名图三元组清单断言辅助（同 default_triples 口径，图名位限定）
fn graph_triples(ds: &MemoryDataset, g: &str) -> Vec<(String, String, String)> {
    let dg = ds.default_graph().unwrap();
    let mut out: Vec<(String, String, String)> = dg
        .quads_in_graph(&NamedNode::new(g.to_string()), None, None, None)
        .map(|q| (tval(&q.s), q.p.0.clone(), tval(&q.o)))
        .collect();
    out.sort();
    out
}

// ===========================================================================
// —— 红步：NPS 四条锚 + pp10 链组合（实现前 Parse 即拒）——
// ===========================================================================

// 覆盖:W3C property-path#nps_a（"Negated property set a"，数据 ex:sa a ex:oa .
// ex:sp ex:p ex:op .，期望仅 (sp,op)——rdf:type 边被 `!a` 排除）
// 单层否定属性集：裸 `!a` 形态 + 括号 `!(iri1|iri2)` 形态（pp10 同族语法面）
#[test]
fn spq_j_nps_simple() {
    let ds = MemoryDataset::new(1);
    insert(
        &ds,
        "http://example.org/sa",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://example.org/oa",
    );
    insert(
        &ds,
        "http://example.org/sp",
        "http://example.org/p",
        "http://example.org/op",
    );
    // nps_a：`?s !a ?o` → 仅 (sp, op)；type 边被排除
    let res = run_query(&ds, "SELECT ?s ?o WHERE { ?s !a ?o }");
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "nps_a 应仅 1 行，实际 {rows:?}");
    assert_eq!(
        rows[0].get("s").map(tval),
        Some("http://example.org/sp".into())
    );
    assert_eq!(
        rows[0].get("o").map(tval),
        Some("http://example.org/op".into())
    );

    // 括号形态 `!(iri1|iri2)`：排除 ex:p1/ex:p2 后仅剩 p3 边（pp10 数据同款）
    let ds2 = MemoryDataset::new(1);
    insert(
        &ds2,
        "http://www.example.org/instance#a",
        "http://www.example.org/schema#p1",
        "http://www.example.org/instance#b",
    );
    insert(
        &ds2,
        "http://www.example.org/instance#a",
        "http://www.example.org/schema#p2",
        "http://www.example.org/instance#c",
    );
    insert(
        &ds2,
        "http://www.example.org/instance#a",
        "http://www.example.org/schema#p3",
        "http://www.example.org/instance#d",
    );
    let res = run_query(
        &ds2,
        "PREFIX ex: <http://www.example.org/schema#>
         PREFIX in: <http://www.example.org/instance#>
         SELECT ?x WHERE { in:a !(ex:p1|ex:p2) ?x }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "!(p1|p2) 应仅 1 行，实际 {rows:?}");
    assert_eq!(
        rows[0].get("x").map(tval),
        Some("http://www.example.org/instance#d".into())
    );
}

// 覆盖:W3C property-path#nps_a_inverse（`!^a`：逆方向排除 type 边 → 仅 (op,sp)）
//      + property-path#nps_inverse（`!^ex:pr`：逆方向排除 pr 边 → 仅 (od,sd)）
// 否定+逆组合：`!^<iri>` 逆方向否定形态（inv(NPS)）
#[test]
fn spq_j_nps_inverse() {
    // nps_a_inverse 数据：ex:sa a ex:oa . ex:sp ex:p ex:op .
    let ds = MemoryDataset::new(1);
    insert(
        &ds,
        "http://example.org/sa",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://example.org/oa",
    );
    insert(
        &ds,
        "http://example.org/sp",
        "http://example.org/p",
        "http://example.org/op",
    );
    let res = run_query(&ds, "SELECT ?s ?o WHERE { ?s !^a ?o }");
    let rows = rows_of(&res);
    // 期望仅 (op, sp)：逆方向排除 rdf:type 后 p 边反转为 (op,sp)；
    // 原方向 (sa,oa)/(sp,op) 均不产出（inv(NPS) 语义，§18.2.2.4）
    assert_eq!(rows.len(), 1, "nps_a_inverse 应仅 1 行，实际 {rows:?}");
    assert_eq!(
        rows[0].get("s").map(tval),
        Some("http://example.org/op".into())
    );
    assert_eq!(
        rows[0].get("o").map(tval),
        Some("http://example.org/sp".into())
    );

    // nps_inverse 数据：ex:sd ex:pd ex:od . ex:sr ex:pr ex:or .
    let ds2 = MemoryDataset::new(1);
    insert(
        &ds2,
        "http://example.org/sd",
        "http://example.org/pd",
        "http://example.org/od",
    );
    insert(
        &ds2,
        "http://example.org/sr",
        "http://example.org/pr",
        "http://example.org/or",
    );
    let res = run_query(
        &ds2,
        "PREFIX ex: <http://example.org/>
         SELECT ?s ?o WHERE { ?s !^ex:pr ?o }",
    );
    let rows = rows_of(&res);
    // 期望仅 (od, sd)：pr 边逆方向被排除，pd 边反转
    assert_eq!(rows.len(), 1, "nps_inverse 应仅 1 行，实际 {rows:?}");
    assert_eq!(
        rows[0].get("s").map(tval),
        Some("http://example.org/od".into())
    );
    assert_eq!(
        rows[0].get("o").map(tval),
        Some("http://example.org/sd".into())
    );
}

// 覆盖:W3C property-path#nps_direct_and_inverse
// （`!(ex:pd|^ex:pr)`：直向排除 pd、逆方向排除 pr → 期望 {(sr,or),(od,sd)}）
// 直接+逆混合否定集：alt(NPS(direct), inv(NPS(inverse))) 两侧并集
#[test]
fn spq_j_nps_direct_and_inverse() {
    let ds = MemoryDataset::new(1);
    insert(
        &ds,
        "http://example.org/sd",
        "http://example.org/pd",
        "http://example.org/od",
    );
    insert(
        &ds,
        "http://example.org/sr",
        "http://example.org/pr",
        "http://example.org/or",
    );
    let res = run_query(
        &ds,
        "PREFIX ex: <http://example.org/>
         SELECT ?s ?o WHERE { ?s !(ex:pd|^ex:pr) ?o }",
    );
    let rows = rows_of(&res);
    // (sr,or)：pr 边原方向（仅直向排除 pd 生效）；(od,sd)：pd 边逆方向
    // （仅逆向排除 pr 生效）——两侧独立排除互不牵连
    let mut got: Vec<(String, String)> = rows
        .iter()
        .map(|r| (tval(r.get("s").unwrap()), tval(r.get("o").unwrap())))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            (
                "http://example.org/od".to_string(),
                "http://example.org/sd".to_string()
            ),
            (
                "http://example.org/sr".to_string(),
                "http://example.org/or".to_string()
            ),
        ],
        "nps_direct_and_inverse 期望 2 行，实际 {rows:?}"
    );
}

// 覆盖:W3C property-path#pp10（in:a !(ex:p1|ex:p2) ?x → 仅 d；路径链中 NPS 段）
// NPS 与零/一/多步组合：NPS 作路径链一段（`!(p1|p2)/q` 序列组合扩展锚）
#[test]
fn spq_j_nps_traversal_combined() {
    let ds = MemoryDataset::new(1);
    insert(
        &ds,
        "http://www.example.org/instance#a",
        "http://www.example.org/schema#p1",
        "http://www.example.org/instance#b",
    );
    insert(
        &ds,
        "http://www.example.org/instance#a",
        "http://www.example.org/schema#p2",
        "http://www.example.org/instance#c",
    );
    insert(
        &ds,
        "http://www.example.org/instance#a",
        "http://www.example.org/schema#p3",
        "http://www.example.org/instance#d",
    );
    // pp10 原题：NPS 单独成路径
    let res = run_query(
        &ds,
        "PREFIX ex: <http://www.example.org/schema#>
         PREFIX in: <http://www.example.org/instance#>
         SELECT ?x WHERE { in:a !(ex:p1|ex:p2) ?x }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "pp10 应仅 1 行，实际 {rows:?}");
    assert_eq!(
        rows[0].get("x").map(tval),
        Some("http://www.example.org/instance#d".into())
    );

    // 链组合扩展：NPS 段与序列组合 `!(p1|p2)/q`（in:a →(非p1/p2)→ d →q→ e）
    insert(
        &ds,
        "http://www.example.org/instance#d",
        "http://www.example.org/schema#q",
        "http://www.example.org/instance#e",
    );
    let res = run_query(
        &ds,
        "PREFIX ex: <http://www.example.org/schema#>
         PREFIX in: <http://www.example.org/instance#>
         SELECT ?y WHERE { in:a !(ex:p1|ex:p2)/ex:q ?y }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "NPS 链组合应仅 1 行，实际 {rows:?}");
    assert_eq!(
        rows[0].get("y").map(tval),
        Some("http://www.example.org/instance#e".into())
    );
}

// ===========================================================================
// —— 提交锚（T3 双审 B I-2）：NPS × EXISTS / NPS × GRAPH ?g——
// ===========================================================================

// 覆盖:SPARQL 1.1 §18.5.1 eval(Path(X,path,Y)) + §18.6 substitute（T3 双审 B I-2
// 锚 ①）：NPS 在 EXISTS 内嵌模式——外层行代入后 NPS 逐行求值。内嵌 `?s !p ?o`
// 经 substitute_pattern 将 s/o 行绑定代入（NPS 成员恒为 IRI 无变量），再按
// §18.5.1 在图 G 上求 NPS({p})。
// 数据：(x1,p,y1)(x1,p2,y2)(x2,p,y3)。逐行判定：{s:x1,o:y2} → x1 经 p2 达 y2
// 命中（p2∉{p}）；{s:x1,o:y1} → x1 经 p 达 y1 被排除；{s:x2,o:y3} → x2 仅 p
// 边被排除。期望仅 1 行 (x1,y2)。
#[test]
fn spq_j_nps_in_exists() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/x1", P, "http://e/y1");
    insert(&ds, "http://e/x1", "http://e/p2", "http://e/y2");
    insert(&ds, "http://e/x2", P, "http://e/y3");
    let res = run_query(
        &ds,
        "SELECT ?s ?o WHERE {
           ?s ?p ?o
           FILTER EXISTS { ?s !<http://example.org/p> ?o }
         }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 1, "NPS×EXISTS 应仅 1 行，实际 {rows:?}");
    assert_eq!(rows[0].get("s").map(tval), Some("http://e/x1".into()));
    assert_eq!(rows[0].get("o").map(tval), Some("http://e/y2".into()));
}

// 覆盖:SPARQL 1.1 §18.5.1（T3 双审 B I-2 锚 ②）：NPS 在 GRAPH ?g 内——FROM NAMED
// 限定命名图枚举，NPS 逐图求值。g1 持 (x1,p1,y1)+(x1,a,o1)（type 边被 `!a` 排除）、
// g2 持 (x2,p2,y2)、g3 持 (x3,p3,y3) 但不在 FROM NAMED 集。期望仅 (g1,x1)/(g2,x2)
// 两行——g3 不枚举、g1 的 type 边不产出。
#[test]
fn spq_j_nps_in_graph_var() {
    let ds = MemoryDataset::new(1);
    insert_graph(
        &ds,
        "urn:t3:g1",
        "http://e/x1",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://e/o1",
    );
    insert_graph(&ds, "urn:t3:g1", "http://e/x1", P, "http://e/y1");
    insert_graph(&ds, "urn:t3:g2", "http://e/x2", P, "http://e/y2");
    insert_graph(&ds, "urn:t3:g3", "http://e/x3", P, "http://e/y3");
    let res = run_query(
        &ds,
        "SELECT ?g ?s FROM NAMED <urn:t3:g1> FROM NAMED <urn:t3:g2> WHERE {
           GRAPH ?g { ?s !a ?o }
         }",
    );
    let rows = rows_of(&res);
    let mut got: Vec<(String, String)> = rows
        .iter()
        .map(|r| (tval(r.get("g").unwrap()), tval(r.get("s").unwrap())))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("urn:t3:g1".to_string(), "http://e/x1".to_string()),
            ("urn:t3:g2".to_string(), "http://e/x2".to_string()),
        ],
        "NPS×GRAPH ?g 应仅 g1/g2 两行，实际 {rows:?}"
    );
}

// ===========================================================================
// —— 红步：FROM 数据集子句（实现前 execute_algebra_full 从不读 alg.dataset）——
// ===========================================================================

// 覆盖:W3C construct#constructwhere04（CONSTRUCT FROM <data.ttl>：FROM 指定图作
// 默认图求值）+ 计划 T3 Step1（FROM <g>：查询在指定默认图上求值）
// FROM 默认图重定向：默认图非空时 FROM 图须胜出（默认图数据不得混入）
#[test]
fn spq_j_from_default_used() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/d", P, "http://e/od");
    insert_graph(&ds, "urn:t3:g1", "http://e/n1", P, "http://e/on1");
    let res = run_query(&ds, "SELECT ?s ?o FROM <urn:t3:g1> WHERE { ?s ?p ?o }");
    let rows = rows_of(&res);
    // 期望仅 FROM 图行 (n1, on1)——默认图 (d, od) 不得混入（FROM 重定向）
    assert_eq!(rows.len(), 1, "FROM 默认图重定向应仅 1 行，实际 {rows:?}");
    assert_eq!(rows[0].get("s").map(tval), Some("http://e/n1".into()));
    assert_eq!(rows[0].get("o").map(tval), Some("http://e/on1".into()));
}

// 覆盖:计划 T3 Step1（FROM NAMED：GRAPH ?g 只枚举 FROM NAMED 图集）
// FROM NAMED 限定命名图枚举：存储另有 g3 时 GRAPH ?g 只枚举 FROM NAMED 两图
#[test]
fn spq_j_from_named_used() {
    let ds = MemoryDataset::new(1);
    insert_graph(&ds, "urn:t3:g1", "http://e/n1", P, "http://e/on1");
    insert_graph(&ds, "urn:t3:g2", "http://e/n2", P, "http://e/on2");
    insert_graph(&ds, "urn:t3:g3", "http://e/n3", P, "http://e/on3");
    let res = run_query(
        &ds,
        "SELECT ?g ?s FROM NAMED <urn:t3:g1> FROM NAMED <urn:t3:g2> WHERE { GRAPH ?g { ?s ?p ?o } }",
    );
    let rows = rows_of(&res);
    // 期望仅 g1/g2 两行——g3 不在 FROM NAMED 集，不得枚举
    assert_eq!(rows.len(), 2, "FROM NAMED 限定枚举应仅 2 行，实际 {rows:?}");
    let mut gs: Vec<String> = rows.iter().map(|r| tval(r.get("g").unwrap())).collect();
    gs.sort();
    assert_eq!(gs, vec!["urn:t3:g1".to_string(), "urn:t3:g2".to_string()]);
}

// 覆盖:ADR-J5（FROM/USING override 优先于 unionDefaultGraph——override 锁测试钉死）
// 同库三态对比：union 开 + 无 FROM → 并集 3 行；union 开 + FROM <g1> → 仅 g1 1 行
#[test]
fn spq_j_from_override_union() {
    let on = ExecConfig {
        union_default: true,
        prebound: None,
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        stats: None,
        score_stats_sink: None,
        score_cache_probe: None,
        service_executor: None,
        disable_wcoj: false,
        // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
    };
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/d", P, "http://e/od");
    insert_graph(&ds, "urn:t3:g1", "http://e/n1", P, "http://e/on1");
    insert_graph(&ds, "urn:t3:g2", "http://e/n2", P, "http://e/on2");
    // 对照：union 开 + 无 FROM → 并集 3 行（基线，防开关语义漂移）
    let res = run_query_cfg(&ds, "SELECT ?s WHERE { ?s ?p ?o }", &on);
    assert_eq!(rows_of(&res).len(), 3, "union 开无 FROM 应 3 行");
    // ADR-J5：union 开 + FROM <g1> → FROM 生效（override），仅 1 行
    let res = run_query_cfg(&ds, "SELECT ?s FROM <urn:t3:g1> WHERE { ?s ?p ?o }", &on);
    let rows = rows_of(&res);
    assert_eq!(
        rows.len(),
        1,
        "FROM override union 应仅 1 行，实际 {rows:?}"
    );
    assert_eq!(rows[0].get("s").map(tval), Some("http://e/n1".into()));
}

// ===========================================================================
// —— 红步：USING 多子句 / USING NAMED（实现前 eval_where → Unsupported）——
// ===========================================================================

// 覆盖:W3C basic-update#insert-using-01（INSERT ... USING g1 USING g2：多 USING 图
// 并集作默认图匹配，INSERT 目标默认图不受影响）+ 计划 T3 Step1（多 USING 图并集求值）
#[test]
fn spq_j_using_multi_graph() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/a", P, "http://e/c");
    insert_graph(&ds, "urn:t3:g1", "http://e/x1", P, "http://e/y1");
    insert_graph(&ds, "urn:t3:g2", "http://e/x2", P, "http://e/y2");
    let u = parse_update(
        "PREFIX : <http://example.org/>
         INSERT { ?s ?p \"q\" }
         USING <urn:t3:g1>
         USING <urn:t3:g2>
         WHERE { ?s ?p ?o }",
    )
    .unwrap();
    execute_update(&ds, &u).unwrap();
    // 期望：默认图 = 原 {a,p,c} + 两 USING 图匹配行插入 {x1,p,q}{x2,p,q}
    let triples = default_triples(&ds);
    assert_eq!(
        triples,
        vec![
            (
                "http://e/a".to_string(),
                P.to_string(),
                "http://e/c".to_string()
            ),
            ("http://e/x1".to_string(), P.to_string(), "q".to_string()),
            ("http://e/x2".to_string(), P.to_string(), "q".to_string()),
        ],
        "多 USING 并集求值后默认图不符，实际 {triples:?}"
    );
}

// 覆盖:计划 T3 Step1（USING NAMED 求值；spec：USING NAMED 限定命名图集，
// 无 USING 时默认图为空）+ 与 dawg-delete-using-02a/06a 同族（GRAPH 子句不
// 命中被排除图）
#[test]
fn spq_j_using_named() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/a", P, "http://e/c");
    insert_graph(&ds, "urn:t3:g1", "http://e/x1", P, "http://e/y1");
    insert_graph(&ds, "urn:t3:g2", "http://e/x2", P, "http://e/y2");
    let u = parse_update(
        "PREFIX : <http://example.org/>
         INSERT { ?s ?p \"q\" }
         USING NAMED <urn:t3:g1>
         WHERE { GRAPH ?g { ?s ?p ?o } }",
    )
    .unwrap();
    execute_update(&ds, &u).unwrap();
    // 期望：GRAPH ?g 只枚举 USING NAMED 图 {g1} → 仅 x1 行插入默认图；
    // g2 不在命名图集不得枚举
    let triples = default_triples(&ds);
    assert_eq!(
        triples,
        vec![
            (
                "http://e/a".to_string(),
                P.to_string(),
                "http://e/c".to_string()
            ),
            ("http://e/x1".to_string(), P.to_string(), "q".to_string()),
        ],
        "USING NAMED 限定枚举后默认图不符，实际 {triples:?}"
    );
}

// 覆盖:SPARQL 1.1 Update §3.1.3（T3 双审 B I-1 修正锚）：WITH 与 USING 共存——
// 「USING/USING NAMED 存在时，WITH 对 WHERE 求值无效（被忽略）」，WITH 仅经
// apply_active_graph 定 INSERT/DELETE 模板目标。红绿证据：实现前（WITH 分支优先）
// WHERE 在 g1 上求值命中 (x1,y1) → g1 增 (x1,"ins")（与规范相悖）；修正后 WHERE
// 读面 = USING 数据集（g2 作默认图）命中 (x2,y2) → g1 增 (x2,"ins")。
#[test]
fn spq_j_with_using_coexist() {
    let ds = MemoryDataset::new(1);
    insert_graph(&ds, "urn:t3:g1", "http://e/x1", P, "http://e/y1");
    insert_graph(&ds, "urn:t3:g2", "http://e/x2", P, "http://e/y2");
    let u = parse_update(
        "PREFIX : <http://example.org/>
         WITH <urn:t3:g1>
         INSERT { ?s :p \"ins\" }
         USING <urn:t3:g2>
         WHERE { ?s ?p ?o }",
    )
    .unwrap();
    execute_update(&ds, &u).unwrap();
    // 期望：WHERE 在 USING 数据集（g2）上命中 → 模板目标 g1 增 (x2,"ins")；
    // g1 自身数据 (x1,y1) 不得被 WHERE 命中（§3.1.3 WITH 被忽略）
    let triples = graph_triples(&ds, "urn:t3:g1");
    assert_eq!(
        triples,
        vec![
            (
                "http://e/x1".to_string(),
                P.to_string(),
                "http://e/y1".to_string()
            ),
            ("http://e/x2".to_string(), P.to_string(), "ins".to_string()),
        ],
        "WITH+USING 共存下 g1 应增 (x2,ins)，实际 {triples:?}"
    );
    // g2 只作读面，内容不变
    assert_eq!(
        graph_triples(&ds, "urn:t3:g2"),
        vec![(
            "http://e/x2".to_string(),
            P.to_string(),
            "http://e/y2".to_string()
        )],
        "USING 图 g2 只作读面不得被写"
    );
}

// ===========================================================================
// —— 回归锁：FROM 显式数据集 × T2 活动图传播交互（改造前即 PASS）——
// ===========================================================================

// 覆盖:T2 exists03 锚 + T3 FROM 交互（计划 T3 Step2 交互专项）：
// FROM <g1> FROM NAMED <g2> 显式数据集下，GRAPH <g2> 内 EXISTS 活动图仍按
// GRAPH 子句在 g2 上求值——FROM 默认图（g1）内的 o2 不得泄漏进 EXISTS 判定；
// union 开亦不叠加（union 仅作用于 Default 扫描，GRAPH 命名图扫描不受影响）。
// 回归锁：T2 活动图传播在 T3 数据集重定向改造后不得退化；实现前即 PASS
// （FROM 被忽略时 EXISTS 同样按活动图 g2 求值），不提供红证据。
#[test]
fn spq_j_from_exists_active_graph() {
    let on = ExecConfig {
        union_default: true,
        prebound: None,
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        stats: None,
        score_stats_sink: None,
        score_cache_probe: None,
        service_executor: None,
        disable_wcoj: false,
        // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
    };
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://e/d", P, "http://e/od");
    // FROM 默认图 g1 持有 (s,p,o2)——若 EXISTS 被 FROM 重定向泄漏，o2 将命中
    insert_graph(&ds, "urn:t3:g1", "http://e/s", P, "http://e/o2");
    // GRAPH 子句活动图 g2 仅持 (s,p,o1)——EXISTS { ?s ?p ?o2 } 在 g2 上不命中
    insert_graph(&ds, "urn:t3:g2", "http://e/s", P, "http://e/o1");
    let res = run_query_cfg(
        &ds,
        "SELECT ?s ?o1 FROM <urn:t3:g1> FROM NAMED <urn:t3:g2> WHERE {
           GRAPH <urn:t3:g2> {
             ?s ?p ?o1
             FILTER EXISTS { ?s ?p <http://e/o2> }
           }
         }",
        &on,
    );
    let rows = rows_of(&res);
    // 期望 0 行：EXISTS 严格在活动图 g2 上求值（无 o2），FROM 默认图 g1 的
    // (s,p,o2) 不得泄漏；同时 FROM NAMED <g2> 使 GRAPH <g2> 在数据集内可达
    assert_eq!(rows.len(), 0, "FROM×EXISTS 交互应 0 行，实际 {rows:?}");
}
