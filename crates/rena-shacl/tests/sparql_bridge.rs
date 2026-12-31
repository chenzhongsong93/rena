//! 批 N T1：SHACL-SPARQL 委托通路（ADR-N1）测试桥 + 向后兼容锁
//!
//! 覆盖:测试设计§2.3 SHC 批 N 段——SparqlEvaluator 委托注入面：
//! ① 桥接实现（rena-sparql dev-dep）select/ask 端到端（含 prebound 种子代入）；
//! ② SnapshotDataset shim 读委托（quads/named_graphs/len）+ 写 Unsupported；
//! ③ ADR-N4：无注入装配时 sh:sparql 维持「忽略 + WARN」现状（向后兼容锁）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。

use rena_rdf::parser::{turtle::TurtleParser, RdfParser};
mod common;

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::shape::ShapesGraph;
use rena_shacl::sparql_eval::{SnapshotDataset, SparqlEvaluator};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::collections::HashMap;

/// 测试桥别名（共享实现 = tests/common/mod.rs ShaclSparqlBridge，T4 runner 同源）
pub(crate) use common::ShaclSparqlBridge as TestSparqlBridge;

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for (s, o) in [("http://e/a", "http://e/o1"), ("http://e/b", "http://e/o2")] {
        tx.insert(&Quad::triple(nn(s), NamedNode::new("http://e/p"), nn(o)))
            .unwrap();
    }
    tx.commit().unwrap();
    ds
}

// 覆盖:批 N T1（委托桥 select/ask + prebound 种子端到端）
#[test]
fn shc_n_bridge_select_ask_with_prebound() {
    let ds = seed();
    let g = ds.default_graph().unwrap();
    let bridge = TestSparqlBridge;
    // select + prebound $this 过滤
    let mut seed_map = HashMap::new();
    seed_map.insert("this".to_string(), nn("http://e/a"));
    let rows = bridge
        .select(
            &g,
            "PREFIX : <http://e/> SELECT ?o WHERE { $this :p ?o }",
            &seed_map,
        )
        .unwrap();
    assert_eq!(rows.len(), 1, "prebound $this=:a 过滤");
    assert_eq!(rows[0].get("o"), Some(&nn("http://e/o1")));
    // ask 形态
    assert!(bridge
        .ask(
            &g,
            "PREFIX : <http://e/> ASK { :a :p :o1 }",
            &HashMap::new()
        )
        .unwrap());
    assert!(!bridge
        .ask(
            &g,
            "PREFIX : <http://e/> ASK { :a :p :o2 }",
            &HashMap::new()
        )
        .unwrap());
}

// 覆盖:批 N T1（SnapshotDataset shim：读委托 + 写 Unsupported）
#[test]
fn shc_n_snapshot_dataset_shim() {
    let ds = seed();
    let g = ds.default_graph().unwrap();
    let shim = SnapshotDataset::new(&g, 1);
    let sg = shim.default_graph().unwrap();
    assert_eq!(sg.quads(None, None, None).count(), 2, "读委托");
    assert!(
        shim.begin_write().is_err(),
        "写通道 Unsupported（校验只读语义）"
    );
}

// 覆盖:批 N T1（ADR-N4 向后兼容锁：无注入装配时 sh:sparql 忽略 + WARN 现状保持）
#[test]
fn shc_n_no_injection_keeps_warn_only() {
    let shapes_ttl = r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix ex: <http://e/> .
        ex:S a sh:NodeShape ;
            sh:targetNode ex:x ;
            sh:sparql [ sh:select "SELECT $this WHERE { $this <http://e/p> ?o }" ] .
    "#;
    let quads: Vec<Quad> = TurtleParser
        .parse(shapes_ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let sg = ShapesGraph::from_quads(&quads).unwrap();
    let ds = seed();
    let g = ds.default_graph().unwrap();
    // 无注入：SPARQL 约束不求值 → conforms + WARN 通道留痕
    let report = CoreValidator::new().validate(&g, &sg).unwrap();
    assert!(report.conforms, "无注入时 sh:sparql 不产违例（现状保持）");
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("SPARQL") && w.contains("ADR-N4")),
        "WARN 通道应留 SPARQL 未求值痕（批 N T3 起解析期入约束 + 求值期忽略 WARN），实际 {:?}",
        report.warnings
    );
}

// ==================== 批 N T3：SPARQL 约束求值锁（SHC-066~070） ====================

mod t3 {
    use super::*;

    /// T3 夹具：shapes+data Turtle → 双图装载（data → 默认图；shapes → 默认图 +
    /// SHAPES_GRAPH_IRI 命名图——shapesGraph-001 机制）→ validate（注入桥）
    fn validate_with_bridge(
        shapes_ttl: &str,
        data_ttl: &str,
        with_shapes_graph: bool,
    ) -> rena_shacl::report::ValidationReport {
        use rena_shacl::sparql_eval::SHAPES_GRAPH_IRI;
        let parse = |t: &str| {
            TurtleParser
                .parse(t.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let shape_quads: Vec<Quad> = parse(shapes_ttl);
        let data_quads: Vec<Quad> = parse(data_ttl);
        let sg = ShapesGraph::from_quads(&shape_quads).unwrap();
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().unwrap();
        for q in &data_quads {
            tx.insert(q).unwrap();
        }
        if with_shapes_graph {
            for q in &shape_quads {
                tx.insert(&Quad {
                    g: Some(NamedNode::new(SHAPES_GRAPH_IRI)),
                    s: q.s.clone(),
                    p: q.p.clone(),
                    o: q.o.clone(),
                })
                .unwrap();
            }
        }
        tx.commit().unwrap();
        let g = ds.default_graph().unwrap();
        CoreValidator::with_sparql_evaluator(std::sync::Arc::new(TestSparqlBridge))
            .validate(&g, &sg)
            .unwrap()
    }

    // 覆盖:测试设计§2.3 SHC-066（sh:sparql SELECT 端到端：$this prebound +
    // 违例字段（focus/value/resultPath/component/sourceShape/message 直通））
    #[test]
    fn shc_n_sparql_select_end_to_end() {
        // sparql-001 同构：标签即违例
        let report = validate_with_bridge(
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:targetNode ex:b ;
    sh:sparql ex:C .
ex:C sh:message "no label" ;
    sh:select "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT $this ?path ?value WHERE { $this ?path ?value . FILTER(?path = rdfs:label) }" .
"#,
            r#"@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:a rdfs:label "L1" .
ex:b rdfs:label "L2" ; rdfs:label "L3" .
"#,
            false,
        );
        assert!(
            !report.conforms,
            "三处标签 → 三违例（实际 {:?} 条）",
            report.results.len()
        );
        assert_eq!(report.results.len(), 3, "{:?}", report.results);
        let r = &report.results[0];
        assert!(matches!(&r.focus_node, Term::NamedNode(n) if n.0 == "http://e/a"));
        assert_eq!(
            r.source_constraint_component.0,
            "http://www.w3.org/ns/shacl#SPARQLConstraintComponent"
        );
        assert_eq!(r.messages.len(), 1, "message 直通");
        assert!(r.result_path.is_some(), "?path 投影回填 resultPath");
        assert!(
            matches!(&r.value, Some(Term::Literal(l)) if l.lexical == "L1"),
            "?value 绑定回填：{:?}",
            r.value
        );
    }

    // 覆盖:测试设计§2.3 SHC-067（$value 未投影回退 focus + ASK validator +
    // 组件参数绑定端到端）
    #[test]
    fn shc_n_value_fallback_and_ask_component() {
        // ① sparql-003 同构：查询只投 $this，?value 缺席 → sh:value = focus
        let report = validate_with_bridge(
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
ex:S a sh:NodeShape ; sh:targetNode ex:x ;
    sh:sparql [ sh:select "SELECT $this WHERE { $this <http://e/bad> ?any }" ] .
"#,
            "@prefix ex: <http://e/> . ex:x ex:bad 1 .",
            false,
        );
        assert_eq!(report.results.len(), 1);
        assert!(
            matches!(&report.results[0].value, Some(Term::NamedNode(n)) if n.0 == "http://e/x"),
            "?value 未投影 → 回退 focus：{:?}",
            report.results[0].value
        );
        // ② 自定义组件 ASK validator：参数绑定 + false → 违例（validator-001 同构）
        let report = validate_with_bridge(
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:Comp rdfs:subClassOf sh:ConstraintComponent ;
    sh:parameter [ sh:path ex:expected ] ;
    sh:validator ex:V .
ex:V a sh:SPARQLAskValidator ;
    sh:ask "ASK { FILTER ($value = $expected) }" .
ex:S a sh:NodeShape ; sh:targetNode ex:x ; ex:expected "ok" .
"#,
            r#"@prefix ex: <http://e/> . ex:x <http://e/anything> 1 ."#,
            false,
        );
        assert!(
            !report.conforms,
            "node 形状 $value=focus=ex:x ≠ $expected=ok → ASK false → 违例"
        );
        assert_eq!(report.results.len(), 1);
        assert_eq!(
            report.results[0].source_constraint_component.0, "http://e/Comp",
            "sourceConstraintComponent = 自定义组件 IRI"
        );
        // ③ 正案：$this 与参数值同 IRI → ASK true → 无违例
        let report = validate_with_bridge(
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:Comp rdfs:subClassOf sh:ConstraintComponent ;
    sh:parameter [ sh:path ex:expected ] ;
    sh:validator ex:V .
ex:V a sh:SPARQLAskValidator ;
    sh:ask "ASK { FILTER ($this = $expected) }" .
ex:S a sh:NodeShape ; sh:targetNode ex:x ; ex:expected ex:x .
"#,
            r#"@prefix ex: <http://e/> ."#,
            false,
        );
        assert!(report.conforms, "$this=$expected=ex:x → ASK true → 无违例");
    }
}

#[allow(dead_code)]
// 覆盖:测试设计§2.3 SHC-071（批 N T3 评审 I-1：lint 规则表 → Failure 映射——
// 五条规则逐项 + 合法形态不误伤）
#[test]
fn shc_n_lint_failure_forms() {
    use rena_shacl::sparql_eval::SparqlEvaluator;
    let ds = seed();
    let g = ds.default_graph().unwrap();
    let bridge = TestSparqlBridge;
    let mut pb = HashMap::new();
    pb.insert("this".to_string(), nn("http://e/a"));
    let lint_fail = |q: &str| {
        bridge
            .select(&g, q, &pb)
            .expect_err("lint 应拒")
            .to_string()
    };
    // ① MINUS
    assert!(lint_fail(
        "PREFIX : <http://e/> SELECT $this WHERE { $this :p ?o MINUS { $this :p :o1 } }"
    )
    .contains("MINUS"));
    // ②a VALUES 提及预绑变量 → 拒（unsupported-sparql-002）
    assert!(
        lint_fail("PREFIX : <http://e/> SELECT $this WHERE { VALUES $this { :a } }")
            .contains("VALUES")
    );
    // ②b 局部 VALUES 不涉及预绑变量 → SHACL 1.2 放行（admission-local-values-draft）
    assert!(bridge
        .select(
            &g,
            "PREFIX : <http://e/> SELECT $this WHERE { VALUES ?x { 1 } }",
            &pb
        )
        .is_ok());
    // ③ SERVICE
    assert!(lint_fail(
        "PREFIX : <http://e/> SELECT $this WHERE { SERVICE <http://x> { ?s ?p ?o } }"
    )
    .contains("SERVICE"));
    // ④a SHACL 1.2 子查询允许隐藏预绑变量（admission-hidden-prebound-subquery-draft）；
    // SHACL 1.1 兼容桥 ShaclSparqlBridge11 仍按 1.1 规则拒绝
    assert!(bridge
        .select(
            &g,
            "PREFIX : <http://e/> SELECT $this WHERE { $this :p ?o . { SELECT ?o WHERE { ?s :p ?o } } }",
            &pb
        )
        .is_ok());
    let bridge11 = common::ShaclSparqlBridge11;
    assert!(bridge11
        .select(
            &g,
            "PREFIX : <http://e/> SELECT $this WHERE { VALUES ?x { 1 } }",
            &pb
        )
        .expect_err("1.1 VALUES 应拒")
        .to_string()
        .contains("VALUES"));
    assert!(
        bridge11
            .select(
                &g,
                "PREFIX : <http://e/> SELECT $this WHERE { $this :p ?o . { SELECT ?o WHERE { ?s :p ?o } } }",
                &pb
            )
            .expect_err("1.1 子查询未投影应拒")
            .to_string()
            .contains("投影")
    );
    assert!(bridge11
        .select(
            &g,
            "PREFIX : <http://e/> SELECT $this WHERE { { SELECT * WHERE { FILTER(?this = :a) } } }",
            &pb
        )
        .expect_err("1.1 SELECT * 应拒")
        .to_string()
        .contains("SELECT *"));
    // ⑤a BIND 重绑定 prebound 变量
    assert!(
        lint_fail("PREFIX : <http://e/> SELECT $this WHERE { BIND(:a AS ?this) }")
            .contains("重绑定")
    );
    // ⑤b 批 R T6 收窄翻转（ADR-R10）：SELECT 约束位 $value 本非预绑（§6.4.1
    // 实读定案）——pb 不含 value 时 BIND(... AS ?value) 为合法计算形态，
    // 放行（SHACL 1.2 sparql/functions 三例实证）；pb 含 value（ASK validator
    // 预绑面，unsupported-006 锚）时仍拒
    assert!(
        bridge
            .select(
                &g,
                "PREFIX : <http://e/> SELECT $this WHERE { BIND(1 AS ?value) }",
                &pb
            )
            .is_ok(),
        "value ∉ pb → 收窄放行"
    );
    let mut pb_value = HashMap::new();
    pb_value.insert("this".to_string(), nn("http://e/a"));
    pb_value.insert("value".to_string(), nn("http://e/v"));
    assert!(
        bridge
            .select(
                &g,
                "PREFIX : <http://e/> SELECT $this WHERE { BIND(1 AS ?value) }",
                &pb_value
            )
            .expect_err("value ∈ pb 应拒")
            .to_string()
            .contains("重绑定"),
        "value ∈ pb → 仍拒（unsupported-006 锚保持）"
    );
    // 合法形态不误伤（BGP + FILTER + 子查询显式投影 prebound 变量）
    assert!(
        bridge
            .select(
                &g,
                "PREFIX : <http://e/> SELECT $this WHERE { $this :p ?o . { SELECT ?this WHERE { FILTER(?this = :a) } } }",
                &pb
            )
            .is_ok(),
        "合法形态不误伤"
    );
}
