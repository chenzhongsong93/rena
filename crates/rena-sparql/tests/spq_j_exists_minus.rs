//! 批 J T2 EXISTS/MINUS 图上下文关联测试（P1-J T2）
//!
//! 红绿证据：红步 = spq_j_exists_active_graph（W3C exists03 活动图传播锚）/
//! spq_j_minus_shared_var_graph（W3C graph-minus 共享变量伪增锚）/
//! spq_j_exists_substitution_shadow（substitute 防捕获 BIND 遮蔽负例）三条在实现前 FAIL
//! （活动图未传播 → EXISTS 内嵌模式在默认图求值；GRAPH ?g 图变量被当普通变量绑入两侧行 →
//! MINUS 共享变量伪增误删；兼容行近似无代入 → 内层 BIND 遮蔽外层时 EXISTS 误判 false）；
//! spq_j_exists_substitution（exists05 正例锚 + exists01 代入锚）为回归锁（实现前即 PASS，
//! 防 substitute 改造退化——I-5 防法③）。
//! T2 双审修复红绿（M-1）：spq_j_exists_bgp_mu_substitution 三例在修复前 FAIL——A2c2
//! （`{ ?x :p ?o BIND(2 AS ?x) }` 组折叠为 Extend{inner: Bgp, target: ?x}）BGP 出现位被改名
//! 表改名 → 未绑定新变量命中任意主语 → EXISTS 误判 true（数据仅 2 时 1 行错）；A2c3
//! （`{ BIND(2 AS ?x) ?x :p ?o }` 组折叠为 Join(Extend{Empty, ?x, 2}, Bgp)）Bgp 同被改名 →
//! 与 BIND 新绑定不相容 → 0 行错（数据仅 1 时应 1 行）；组合锚（BGP + BIND + FILTER 三件
//! 套）修复前后均 1 行（改名前 BGP 未绑定新变量恰命中、FILTER 见新名 2，行为巧合一致）。
//! 修复后 A2c2 → 0 行 / A2c3 → 1 行 / 组合锚保持 1 行，全部转绿。
//!
//! ## 语义模型定稿（T2 评审 M-1，对照 SPARQL 1.1 §18.6 字面读法与 Jena 行为）
//!
//! substitute 捕获避免代入（外层行 μ → 内嵌模式）中，变量出现位分两类：
//! - **BGP 出现位（三元组 s/p/o、属性路径、GRAPH 图名）**：恒按外层行 μ 值代入，不受
//!   内层 BIND 目标遮蔽影响——§18.6 字面读法把全部出现位一律代入，Jena 实证为 BGP 位
//!   代入、BIND 目标不动；本实现按 Jena 行为定稿（本文件三例锚定）。
//! - **表达式引用位（FILTER 条件 / 后续 BIND 表达式）**：词法遮蔽——同组内 BIND 之后的
//!   引用见新名（防捕获重命名），BIND 自身表达式内的同名引用按外层 μ 代入（求值先于
//!   绑定）。组折叠后 Filter 外裹 Extend：Filter 表达式按全遮蔽表代入（见新名），Extend
//!   的 inner 与 expr 按排除自身遮蔽名的表代入（见 physical.rs substitute_pat 注释）。
//!
//! ## 已知设计分歧（T2 双审登记，不开码）
//!
//! - **I-1（词法遮蔽整体分歧）**：词法遮蔽模型（BIND 目标遮蔽组内其后引用）与 §18.6
//!   字面 substitute（全部出现位一律代入）的整体分歧——嵌套 EXISTS 内 BIND 遮蔽最内层
//!   可见性、UNION 支遮蔽泄漏（BIND 于 UNION 一支、另一支同名词照改名）均按词法模型
//!   设计自锁，对照 Jena 行为注记，待 W3C 覆盖或主 agent 裁决。
//! - **I-2（EXISTS 内 SELECT 子查询递归代入）**：**批 T 清偿（ADR-T7，Debt #50 翻转）**
//!   ——Subquery = 独立作用域不代入（Jena 对齐主流口径）；原递归代入行为锁
//!   `spq_n_prebound.rs` ④ 同步翻转；新锁 SPQ-186/187（spq_t_scope50.rs）。
//! - **I-4（MINUS 图变量病态同名过度排除）**：`GRAPH ?g { ?g :p :o MINUS { ?g :q :o } }`
//!   类图变量与组内三元组主语同名时，共享变量判定把图变量计入 → 过度排除——spec 未
//!   定义、主流引擎行为分歧；根治方向：图变量绑定移至 GRAPH 算子输出边界（不再由
//!   扫描侧绑入行），登记待后续批次。
//! - **审查A 观察①**：MINUS 在 GRAPH 外的形态（`{ GRAPH ?g { A } } MINUS { GRAPH ?g { C } }`）
//!   排除不覆盖图变量同名侧——与 I-4 同根（图变量绑定位置），一并登记。
//! - **审查A 观察②**：`?foo` 形态 IRI 谓语位在 EXISTS 内按变量占位处理（批 H 既有编码
//!   约定：PredicatePat::Iri("?v") 占位 + substitute_predicate 按变量代入）。
//! - **审查A 观察③**：嵌套 GRAPH 变量仅绑最内层（`GRAPH ?g { GRAPH ?g2 { … } }` 时仅
//!   ?g2 绑入行）——v1 既有简化，非 T2 引入，登记留档。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；批次 base commit：2ca91c2。
//!
//! 覆盖:W3C 套件 exists#exists03 + negation#graph-minus（T2 摘除 2 条豁免转绿）
//!      + 测试设计§2.2 SPQ 语义段（substitute 防捕获：BIND 遮蔽负例 + exists05 正例锚）
//!      + T2 评审 M-1（BGP 出现位 μ 代入 vs BIND 目标词法遮蔽，三例实证）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, Bindings, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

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

/// 默认图插入辅助
fn insert(ds: &MemoryDataset, s: &str, p: &str, o: &str) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(nn(s), NamedNode::new(p), nn(o)))
        .unwrap();
    tx.commit().unwrap();
}

/// 字面量主语插入辅助（M-1 三例专用）：BIND(1 AS ?x) 绑 xsd:integer 字面量 1，
/// μ 代入后 BGP 主语位为字面量常量，仅字面量主语数据可命中——数据面如此构造是为
/// 隔离 substitute 机制分歧实证（RDF 1.1 禁字面量主语，rena 存储层不设防，测试专用）
fn insert_lit_subject(ds: &MemoryDataset, s: &str, p: &str, o: &str) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        s: Term::Literal(Literal {
            lexical: s.into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,

            dir: None,
        }),
        p: NamedNode::new(p),
        o: nn(o),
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

// ===========================================================================
// —— 红步（实现前 FAIL，实现后转绿）——
// ===========================================================================

// 覆盖:W3C exists#exists03（"Exists within graph pattern"，rdfs:comment：
// "Checks that exists is interpreted within named graph"）
// 活动图传播：GRAPH <exists02.ttl> 内的 FILTER EXISTS 须在活动图（该命名图）上求值——
// 内嵌模式 { ?s ?p ex:o2 } 代入外层行后按传播的图扫描；当前 Filter 算子 expr 求值
// 用外层 ctx（默认图），exists 在默认图求值 → 无 b:p:o2 行 → 全滤光（红）
#[test]
fn spq_j_exists_active_graph() {
    let ds = MemoryDataset::new(1);
    // 命名图 exists02.ttl（W3C exists03 graphData）：:a :p :o1 .  :b :p :o1, :o2 .
    insert_graph(
        &ds,
        "exists02.ttl",
        "http://www.example.org/a",
        "http://www.example.org/p",
        "http://www.example.org/o1",
    );
    insert_graph(
        &ds,
        "exists02.ttl",
        "http://www.example.org/b",
        "http://www.example.org/p",
        "http://www.example.org/o1",
    );
    insert_graph(
        &ds,
        "exists02.ttl",
        "http://www.example.org/b",
        "http://www.example.org/p",
        "http://www.example.org/o2",
    );
    // 默认图（exists01.ttl 同款）——exists03 查询全程在 GRAPH <exists02.ttl> 内，默认图不命中
    insert(
        &ds,
        "http://www.example.org/s",
        "http://www.example.org/p",
        "http://www.example.org/o",
    );
    let res = run_query(
        &ds,
        "PREFIX ex: <http://www.example.org/>
         SELECT * WHERE {
           GRAPH <exists02.ttl> {
             ?s ?p ex:o1
             FILTER EXISTS { ?s ?p ex:o2 }
           }
         }",
    );
    let rows = rows_of(&res);
    // 期望（exists03.srx）：仅 b 行（EXISTS 在命名图内命中 b:p:o2；a 行无 o2 被滤）
    assert_eq!(rows.len(), 1, "exists03 应仅返回 b 行，实际 {rows:?}");
    let row = &rows[0];
    assert_eq!(
        row.get("s").map(tval),
        Some("http://www.example.org/b"),
        "s 应为 :b，实际 {row:?}"
    );
    assert_eq!(
        row.get("p").map(tval),
        Some("http://www.example.org/p"),
        "p 应为 :p，实际 {row:?}"
    );
}

// 覆盖:W3C negation#graph-minus（rdfs:comment：
// "The outer GRAPH operator variable is not implied when checking that sides of the MINUS are disjoint."）
// MINUS 共享变量伪增修复：GRAPH ?g 的图变量是 GRAPH 算子级绑定（SPARQL §18.2.2.6：
// 内层模式在逐图上求值后 μ ∪ {(?g, G')}），不得并入 MINUS 共享变量集合——
// 当前 execute_scan/execute_path 把 ?g 当普通变量绑入两侧行 → dom(μ1)∩dom(μ2)={?g}
// 伪共享 → 行被误删（红）
#[test]
fn spq_j_minus_shared_var_graph() {
    let ds = MemoryDataset::new(1);
    // 命名图（W3C graph-minus graphData 同款）：:a :p :o .
    insert_graph(
        &ds,
        "urn:t2:g1",
        "http://example/a",
        "http://example/p",
        "http://example/o",
    );
    let res = run_query(
        &ds,
        "PREFIX : <http://example/>
         SELECT * WHERE {
           GRAPH ?g {
             ?a :p :o
             MINUS {
               ?b :p :o
             }
           }
         }",
    );
    let rows = rows_of(&res);
    // 期望（graph-minus.srx）：a 行保留（两侧行共享变量应为空集；?g 不参与判定）；
    // SELECT * 同时钉死图变量在 GRAPH 算子输出侧仍正确绑定
    assert_eq!(rows.len(), 1, "graph-minus 应保留 a 行，实际 {rows:?}");
    let row = &rows[0];
    assert_eq!(
        row.get("a").map(tval),
        Some("http://example/a"),
        "a 应为 :a，实际 {row:?}"
    );
    assert_eq!(
        row.get("g").map(tval),
        Some("urn:t2:g1"),
        "?g 应绑定图名，实际 {row:?}"
    );
}

// 覆盖:测试设计§2.2 SPQ 语义段 substitute 防法②（BIND 遮蔽负例，I-5）：
// EXISTS 内 BIND 重绑定外层同名变量时，内层遮蔽优先，外层代入不得覆盖内层新绑定
// （捕获避免：BIND 目标重命名防捕获）——当前兼容行近似（execute 内层模式后与
// 外层行比对共享变量）把内层 BIND 绑定当「同变量」比对 → 1≠2 不兼容 → EXISTS 误判
// false → 行被误删（红）
#[test]
fn spq_j_exists_substitution_shadow() {
    let ds = MemoryDataset::new(1);
    // 负例①：内层 BIND(2 AS ?x) 遮蔽外层 ?x=1 → 代入后内层模式恒真 → 行保留
    let res = run_query(
        &ds,
        "SELECT * WHERE { BIND(1 AS ?x) FILTER EXISTS { BIND(2 AS ?x) } }",
    );
    let rows = rows_of(&res);
    assert_eq!(
        rows.len(),
        1,
        "BIND 遮蔽负例①：EXISTS 应恒真行保留，实际 {rows:?}"
    );
    assert_eq!(
        rows[0].get("x").map(tval),
        Some("1"),
        "外层 ?x 应保持 1，实际 {rows:?}"
    );
    // 负例②（捕获避免重命名）：内层 BIND(?x+1 AS ?x) 的表达式引用外层 ?x（代入为 1），
    // 目标重命名后 FILTER(?x=2) 命中内层新绑定 → 恒真 → 行保留
    let res2 = run_query(
        &ds,
        "SELECT * WHERE { BIND(1 AS ?x) FILTER EXISTS { BIND(?x + 1 AS ?x) FILTER(?x = 2) } }",
    );
    let rows2 = rows_of(&res2);
    assert_eq!(
        rows2.len(),
        1,
        "BIND 遮蔽负例②：重命名后应恒真行保留，实际 {rows2:?}"
    );
    assert_eq!(
        rows2[0].get("x").map(tval),
        Some("1"),
        "外层 ?x 应保持 1，实际 {rows2:?}"
    );
}

// 覆盖:T2 评审 M-1（substitute 改名表误改 BGP 三元组出现位——语义模型定稿：BGP
// 出现位按外层 μ 代入；BIND 目标遮蔽仅作用于组内其后引用（FILTER/后续 BIND 表达式），
// 对照 §18.6 字面读法与 Jena 行为，详见文件头「语义模型定稿」段）
// 红绿证据：A2c2/A2c3 在修复前 FAIL（见头注释红绿证据段），修复后转绿；组合锚
// 修复前后均 1 行（锚定「BGP 命中 + FILTER 见新名」合流行为）
#[test]
fn spq_j_exists_bgp_mu_substitution() {
    let ds = MemoryDataset::new(1);
    // A2c2：BGP 在 BIND 前 → 出现位按外层 μ 代入（BGP ?x→1）→ 数据仅字面量 2
    // 无匹配 → EXISTS false → 0 行（修复前改名表把 BGP ?x 改新名 → 未绑定新变量
    // 命中任意主语 → 误判 1 行）
    insert_lit_subject(&ds, "2", "http://ex/p", "http://ex/o");
    let res = run_query(
        &ds,
        "PREFIX : <http://ex/>
         SELECT * WHERE { BIND(1 AS ?x) FILTER EXISTS { ?x :p ?o BIND(2 AS ?x) } }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 0, "A2c2：BGP ?x→1 无匹配应 0 行，实际 {rows:?}");
    // A2c3：BGP 在 BIND 后（Join 右支）→ 出现位仍按外层 μ 代入（BGP ?x→1 命中），
    // BIND 目标再遮蔽（表达式引用位词法遮蔽）→ EXISTS true → 1 行（修复前改名
    // 表把 Join 右支 BGP ?x 改新名 → 与 BIND 新绑定不相容 → 误判 0 行）
    let ds3 = MemoryDataset::new(1);
    insert_lit_subject(&ds3, "1", "http://ex/p", "http://ex/o");
    let res3 = run_query(
        &ds3,
        "PREFIX : <http://ex/>
         SELECT * WHERE { BIND(1 AS ?x) FILTER EXISTS { BIND(2 AS ?x) ?x :p ?o } }",
    );
    let rows3 = rows_of(&res3);
    assert_eq!(rows3.len(), 1, "A2c3：BGP ?x→1 命中应 1 行，实际 {rows3:?}");
    assert_eq!(
        rows3[0].get("x").map(tval),
        Some("1"),
        "外层 ?x 应保持 1，实际 {rows3:?}"
    );
    // 组合锚：BGP 命中（μ 代入 1）+ BIND 再遮蔽 + FILTER 见新名（2）——三机制合流
    // 行保留；修复前同名巧合（改名后 BGP 未绑定新变量恰命中）结果一致，锚定防漂移
    let dsc = MemoryDataset::new(1);
    insert_lit_subject(&dsc, "1", "http://ex/p", "http://ex/o");
    let resc = run_query(
        &dsc,
        "PREFIX : <http://ex/>
         SELECT * WHERE { BIND(1 AS ?x) FILTER EXISTS {
           ?x :p ?o BIND(2 AS ?x) FILTER(?x = 2)
         } }",
    );
    let rowsc = rows_of(&resc);
    assert_eq!(
        rowsc.len(),
        1,
        "组合锚：BGP 命中 + FILTER 见新名 2 应 1 行，实际 {rowsc:?}"
    );
    assert_eq!(
        rowsc[0].get("x").map(tval),
        Some("1"),
        "组合锚外层 ?x 应保持 1，实际 {rowsc:?}"
    );
}

// ===========================================================================
// —— 回归锁（改造前即 PASS，非红步）——
// ===========================================================================

// 覆盖:W3C exists#exists05（"Nested negative exists in positive exists"）正例锚 +
// exists#exists01 代入锚：substitute 改造后外层绑定代入内嵌模式（正常命中/嵌套
// NOT EXISTS 语义）不得退化（I-5 防法③）
#[test]
fn spq_j_exists_substitution() {
    let ds = MemoryDataset::new(1);
    // 默认图（exists01.ttl 同款）：:s :p :o, :o1, :o2 .  :t :p :o1, :o2 .
    for o in [
        "http://www.example.org/o",
        "http://www.example.org/o1",
        "http://www.example.org/o2",
    ] {
        insert(
            &ds,
            "http://www.example.org/s",
            "http://www.example.org/p",
            o,
        );
    }
    for o in ["http://www.example.org/o1", "http://www.example.org/o2"] {
        insert(
            &ds,
            "http://www.example.org/t",
            "http://www.example.org/p",
            o,
        );
    }
    // exists05：嵌套 NOT EXISTS——:s 行 EXISTS 内 :s :p :o1 命中但 NOT EXISTS { :s :p :o2 }
    // 不命中（o2 在数据中）→ 内层滤空 → 外层 EXISTS false → 空结果
    let res = run_query(
        &ds,
        "PREFIX ex: <http://www.example.org/>
         SELECT * WHERE {
           ?s ?p ex:o
           FILTER EXISTS { ?s ?p ex:o1 FILTER NOT EXISTS { ?s ?p ex:o2 } }
         }",
    );
    let rows = rows_of(&res);
    assert_eq!(rows.len(), 0, "exists05 应为空结果，实际 {rows:?}");
    // exists01 锚：外层绑定代入内嵌模式正常命中（:s 行全保留，:t 行因无 :t :p :o 被滤）
    let res2 = run_query(
        &ds,
        "PREFIX ex: <http://www.example.org/>
         SELECT * WHERE { ?s ?p ?o FILTER EXISTS { ?s ?p ex:o } }",
    );
    let rows2 = rows_of(&res2);
    assert_eq!(
        rows2.len(),
        3,
        "exists01 应为 3 行（:s 的 o/o1/o2），实际 {rows2:?}"
    );
    for r in rows2 {
        assert_eq!(
            r.get("s").map(tval),
            Some("http://www.example.org/s"),
            "s 应全为 :s，实际 {rows2:?}"
        );
    }
}

/// 项字符串视图（NamedNode→IRI、Literal→lexical、BlankNode→标签）
fn tval(t: &Term) -> &str {
    match t {
        Term::NamedNode(n) => &n.0,
        Term::Literal(l) => &l.lexical,
        Term::BlankNode(b) => b,
        Term::Triple(_) => "<<triple>>",
    }
}
