//! 执行器重写（Algebra→物理计划→执行）测试（批 D T4）
//!
//! 覆盖：BGP join 经 Algebra、OPTIONAL LeftJoin、UNION、FILTER、IndexNestedLoop 下推、
//! SERVICE 联邦 mock（ADR-D9）、GRAPH 命名图实查（批 B/D 接口调和）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self};
use rena_sparql::exec::{execute_algebra, execute_algebra_with_config, Bindings, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn term(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

/// 星型夹具：c1/c2 各挂 name/age 两条
fn setup_star() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for (s, p, o) in [
            ("http://e/c1", "http://e/name", "http://e/裴澈"),
            ("http://e/c1", "http://e/age", "http://e/25"),
            ("http://e/c2", "http://e/name", "http://e/林溪"),
            ("http://e/c2", "http://e/age", "http://e/22"),
        ] {
            tx.insert(&Quad {
                s: term(s),
                p: nn(p),
                o: term(o),
                g: None,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds
}

// 覆盖:测试设计§2.2 SPQ-061~070（执行器 join 正确性：Algebra→物理→执行结果正确）
#[test]
fn spq064_bgp_join_via_algebra() {
    let ds = setup_star();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s ?n WHERE { ?s :name ?n . ?s :age ?a }")
        .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 2, "star join 返回 2 行");
}

// 覆盖:测试设计§2.2 SPQ-061~070（OPTIONAL：左侧未匹配行全保留）
#[test]
fn spq065_optional_leftjoin() {
    let ds = setup_star();
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s ?n WHERE { ?s :name ?n OPTIONAL { ?s :missing ?m } }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 2, "OPTIONAL 左侧全部保留");
}

// 覆盖:测试设计§2.2 SPQ-061~070（UNION：两侧结果合并）
#[test]
fn spq066_union_results() {
    let ds = setup_star();
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s WHERE { { ?s :name ?n } UNION { ?s :age ?a } }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 4);
}

// 覆盖:测试设计§2.2 SPQ-061~070（FILTER：Eq 求值过滤）
#[test]
fn spq067_filter() {
    let ds = setup_star();
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :age ?a . FILTER(?a = <http://e/25>) }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 1);
}

// 覆盖:#债36（P1-I T3 补丁轮）FILTER 等值——typed FILTER 字面量命中 canonical 库存
// （RDF 1.1 §3.3 plain ≡ xsd:string，双侧归一 datatype None 后 derived 判等；
// 示例 q02 FILTER(?id = "pei") 同款形态，修复前 Some ≠ None rena 侧 0 行）
#[test]
fn filter_typed_string_eq_matches_canonical_store() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for (s, id) in [("http://e/pei", "pei"), ("http://e/qin", "qin")] {
            tx.insert(&Quad {
                s: term(s),
                p: nn("http://e/characterId"),
                o: Term::Literal(rena_rdf::term::Literal {
                    lexical: id.into(),
                    datatype: None, // canonical simple literal（摄入归一后库存形态）
                    lang: None,

                    dir: None,
                }),
                g: None,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s ?id WHERE { ?s :characterId ?id . FILTER(?id = \"pei\"^^<http://www.w3.org/2001/XMLSchema#string>) }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(
        rows.len(),
        1,
        "typed FILTER 字面量应命中 canonical 库存（#债36）"
    );
    assert_eq!(
        rows[0].get("s"),
        Some(&term("http://e/pei")),
        "命中行应为 pei 实体"
    );
}

// 覆盖:测试设计§2.2 SPQ-061~070（IndexNestedLoop：已绑定变量下推右侧扫描）
#[test]
fn spq068_index_nested_loop_pushdown() {
    let ds = setup_star();
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :age ?a . ?s :name <http://e/林溪> }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 1);
}

// 覆盖:SERVICE 联邦注入面（批 CE-A1：ADR-D9 mock 闭包通路退役，
// 改 ServiceExecutor trait 注入——零网络红线保持）
#[test]
fn spq069_service_executor_injection() {
    struct Stub;
    impl rena_sparql::exec::service::ServiceExecutor for Stub {
        fn execute(
            &self,
            endpoint: &str,
            _query: &str,
        ) -> Result<Vec<Bindings>, rena_sparql::error::ExprError> {
            if endpoint == "http://mock/sparql" {
                let mut r = std::collections::HashMap::new();
                r.insert("s".into(), term("http://e/mocked"));
                Ok(vec![r])
            } else {
                Err(rena_sparql::error::ExprError::Value(
                    "unknown endpoint".into(),
                ))
            }
        }
    }
    let ds = setup_star();
    let q = parse_query("SELECT ?s WHERE { SERVICE <http://mock/sparql> { ?s a <http://e/C> } }")
        .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let cfg = ExecConfig {
        service_executor: Some(std::sync::Arc::new(Stub)),
        ..ExecConfig::default()
    };
    let rows = execute_algebra_with_config(&ds, &alg, &cfg).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("s"), Some(&term("http://e/mocked")));
}

// 覆盖:测试设计§2.2 SPQ-061~070（GRAPH 命名图：批 B/D 接口调和后实查命名图读视图）
#[test]
fn spq070_graph_named() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            s: term("http://e/s"),
            p: nn("http://e/p"),
            o: term("http://e/o"),
            g: Some(nn("http://e/g1")),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let q =
        parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { GRAPH :g1 { ?s ?p ?o } }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // 接口调和后：GRAPH :g1 经 quads_in_graph 实查命名图，应命中唯一 quad
    assert_eq!(rows.len(), 1, "GRAPH :g1 应查到命名图数据");
    assert_eq!(rows[0].get("s"), Some(&term("http://e/s")));
    // 查不存在的命名图 → 空结果（quads_in_graph g 未登记）
    let q2 =
        parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { GRAPH :g404 { ?s ?p ?o } }").unwrap();
    let alg2 = algebra::translate(&q2).unwrap();
    let rows2 = execute_algebra(&ds, &alg2).unwrap();
    assert!(rows2.is_empty(), "不存在的命名图应空结果");
}

// 覆盖:测试设计§2.2 SPQ-017（Minus disjoint-domain 豁免：无共享变量不移除左行）
#[test]
fn spq071_minus_disjoint_domain_keeps_left() {
    let ds = setup_star();
    // 左支 ?s :name ?n（变量 s/n），右支常量三元组（无共享变量）——左行全部保留
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :name ?n MINUS { <http://e/x> <http://e/y> <http://e/z> } }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 2, "disjoint-domain MINUS 左行全部保留");
}

// 覆盖:测试设计§2.2 SPQ-017（Minus 非 disjoint：共享变量且兼容才移除）
#[test]
fn spq072_minus_shared_var_removes_compatible() {
    let ds = setup_star();
    // 左支 ?s :name ?n，右支 ?s :age ?a（共享 ?s）——兼容的左行被移除
    let q =
        parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :name ?n MINUS { ?s :age ?a } }")
            .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // setup_star 的 c1/c2 都有 name 和 age，共享 ?s 且兼容——全部移除
    assert_eq!(rows.len(), 0, "共享变量且兼容的左行被移除");
}

// 覆盖:测试设计§2.2 SPQ-007（GROUP BY + COUNT 聚合）
#[test]
fn spq073_group_by_count() {
    let ds = setup_star();
    let q = parse_query("PREFIX : <http://e/>\nSELECT (COUNT(?s) AS ?c) WHERE { ?s :name ?n }")
        .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 1, "聚合产出单行");
    // COUNT(?s) = 2（c1/c2）
    assert_eq!(
        rows[0].get("c").map(|t| match t {
            Term::Literal(l) => l.lexical.as_str(),
            _ => "",
        }),
        Some("2"),
        "COUNT(?s) = 2"
    );
}

// 覆盖:测试设计§2.2 SPQ-014（DISTINCT 去重）
#[test]
fn spq074_distinct_dedup() {
    let ds = setup_star();
    let q = parse_query("PREFIX : <http://e/>\nSELECT DISTINCT ?n WHERE { ?s :name ?n }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 2, "DISTINCT ?n 去重（裴澈/林溪）");
}

// 覆盖:测试设计§2.2 SPQ-019（ORDER BY + LIMIT）
#[test]
fn spq075_order_by_limit() {
    let ds = setup_star();
    let q =
        parse_query("PREFIX : <http://e/>\nSELECT ?s ?a WHERE { ?s :age ?a } ORDER BY ?a LIMIT 1")
            .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 1, "LIMIT 1 只留一行");
}
